# Control-plane contracts

Phase 1 gave Cyberdeck durable, broker-owned Claude and Codex **sessions**: live PTYs that move
between attached and detached presentation for the life of the broker. Phase 2/3 adds a **control
plane** for bounded **jobs**: units of work with an immutable request, a lifecycle, and a terminal
result. This note defines the shared contracts, the ownership boundaries, the invariants they
enforce, and the dependency direction between layers. A1 defines only the contracts (types + Zod
validation + pure guards). It implements no job execution, adapter process, persistence, artifact
storage, App Server transport, worktree mutation, scheduler, budget enforcement, or reconciliation.

## Unattended operation

The [autonomy manifesto](../../MANIFESTO.md) and [ADR 0002](../adr/0002-unattended-operation.md)
govern this requirement. See the [open issues](autonomy-issues.md) for the current evidence.

**Assume the operator is away from the computer.** Once the operator delegates work, Cyberdeck
and the responsible agent must carry it through launch, execution, recovery and result delivery
within the authority already granted. Any step that requires a person at the host to press a key,
advance a routine dialog or repeat an instruction is an operational defect. Record it even when
someone at the keyboard unblocks the run.

For each transition, ask what happens with every local client detached.

- If the decision is already covered, take the scoped action, record the result and continue.
- If authority is missing or the choice genuinely belongs to the operator, preserve the work and
  surface the decision remotely with its scope, consequences and safe choices. Resume the same
  request once authorized. If a provider requires physical presence, disclose that limitation
  before launch and mark the path unsupported for unattended use.
- If the outcome is uncertain, reconcile the original request against durable evidence. Preserve
  safety checks and pending work across recovery. The operator should never have to say
  “continue” solely to advance an internal transition.

On 2026-12-22, Strigoi acknowledged recovery but an Orc launch and four worker starts returned
`STRIGOI_FROZEN` while the foreground turn was finishing. The same resident was ready on the next
turn. Test this transition with the operator away. Preserve the request through the hold, recheck
authority after recovery and continue eligible work without a second operator message.

For the startup test, require evidence that the instruction ran exactly once and its result
reached the controller, including after a reconnect. Process liveness and manual recovery
cannot establish unattended readiness. See
[provider startup and trust](provider-interactive-prompts.md#unattended-startup) and
[Claude Auto mode](claude-adapter.md#auto-only-operation).

## Session is not job

A **session** (`src/domain/session.ts`) is a live provider process and PTY. It has execution state
and attachment state, may receive many prompts over time, and is not bounded.

A **job** (`src/domain/job.ts`) is bounded. It has one immutable `JobRequest` (an instruction, an
explicit provider, an independent sandbox, optional opaque model/role) and settles into exactly one
terminal outcome. The two are kept deliberately separate:

- `JobRecord.sessionId` is **optional**. A job MAY use a session/runtime, but one job is not one
  provider process, and a job MUST NOT redefine attachment state as job state.
- A job's lineage (`parentJobId`) is a job tree, distinct from a session's ancestry
  (`parentSessionId`).
- Session lifecycle uses the coarse `active` state; a job carries its own lifecycle union.

## Contracts (all under `src/domain/`)

| Module | Contract | Notes |
|--------|----------|-------|
| `control-plane.ts` | `CONTROL_PLANE_SCHEMA_VERSION`, `schemaVersionField`, branded ids (`JobId`, `DelegationId`, `CorrelationId`, `ArtifactId`, `LeaseId`), `SessionId`, `TimestampSchema`, `ControlPlaneErrorCodeSchema` | Shared primitives and the cross-process error vocabulary. |
| `provider-registration.ts` | Open `ProviderIdSchema` (lowercase slug), `ProviderDescriptorSchema`, `ProviderRegistry` port, `validateRegisteredProvider` | Extensible registration seam. Not closed to `codex \| claude`. |
| `job.ts` | `JobRequestSchema` (immutable), `JobLifecycleSchema`, `JobResultSchema`, `JobRecordSchema`, `JobReportSchema`, `JobErrorSchema` | Bounded job, its states, and the report-back envelope. |
| `delegation.ts` | `DelegationIntentSchema` | Explicit delegation intent + parent/correlation ids. |
| `artifact.ts` | `ContentReferenceSchema`, `ArtifactDescriptorSchema` | Structured descriptors and content references. No storage. |
| `lease.ts` | `LeaseStateSchema`, `WorktreeLeaseSchema` | Repository/worktree lease records. No lease behavior. |
| `budget.ts` | `ConcurrencyDeclarationSchema`, `BudgetDeclarationSchema`, `BudgetUsageSchema` | Declarations/usage. No scheduling. |
| `dispatch.ts` | `DispatchRequestSchema`, `DispatchAcceptedSchema`, `CancellationRequestSchema`, `CancellationResultSchema`, `JobDispatchAdapter` port | Provider-neutral dispatch/completion/cancellation port. |

## Invariants

**Neutrality (unchanged from Phase 1, extended to jobs).** Provider is always explicit. In the job
plane it is an open, runtime-validated slug that must be explicitly registered
(`validateRegisteredProvider`) — arbitrary strings are rejected until a descriptor is registered.
Model and role are optional opaque strings with no capabilities or routing semantics. Sandbox is
independent. There is no provider ranking, model recommendation, automatic provider/model fallback,
or role catalog anywhere in these contracts. `ProviderDescriptor` carries neutral identity metadata
only (id + display name); it has no rank, priority, or capability field.

**Extensible provider identity.** The shared provider type is a slug, not a `codex | claude` union,
so adding a provider does not reopen a closed type. `BUILTIN_PROVIDER_IDS` seeds the known providers.
Integrated B1 evidence finalizes the canonical provider ids as `cursor` and `antigravity`, with
observed executable mappings `cursor -> agent` and `antigravity -> agy`. They are listed as planned
ids by the shared registration module, and both now have bounded job adapters plus interactive
session adapters registered by the broker. An arbitrary syntactically valid id still remains
unsupported until a concrete adapter is registered. The session contract consumes the same open
`ProviderIdSchema`; the CLI and MCP presentation list the four canonical registered providers.

**A2 contract ratification.** A2 added optional `usage` to `JobReportSchema` so adapters can report
provider-neutral usage through the frozen dispatch/report port. This additive field is approved:
absence means unknown and must never be interpreted as zero. The `JobDispatchAdapter` interface
itself remains unchanged.

**A4 runtime interruption extension.** `RUNTIME_INTERRUPTED` is a neutral transport-loss error used
when a supervised runtime disappears before validated terminal completion. The control plane maps
that report to the existing durable `interrupted` lifecycle rather than fabricating a terminal
provider result. It retains correlation diagnostics and never redispatches. See
[`app-server-and-worktree-leases.md`](app-server-and-worktree-leases.md).

**Invalid lifecycle data is unrepresentable.** `JobLifecycleSchema` is a discriminated union where
only the `settled` status carries a `result`. A running job cannot hold a terminal result, a
recovered `interrupted` job must carry an interruption timestamp and reason, and a settled job
cannot omit its result. `JobResultSchema` pairs each outcome with exactly its required payload
(`failed` requires an error; `completed`/`failed` require an artifacts array). `CancellationResult`
cannot be a refusal without a code.

**Forward compatibility is deliberate.** Every cross-process envelope carries `schemaVersion`
(defaulting to the current version when omitted). Record schemas strip unknown keys rather than
rejecting them, so a newer producer's extra field is ignored by an older reader instead of being
fatal. `SchemaVersionSchema` accepts any positive integer so a reader can gate on a version it does
not yet understand and raise `SCHEMA_VERSION_UNSUPPORTED`.

**Identifiers are branded.** Control-plane ids are branded UUIDs, so passing a `LeaseId` where a
`JobId` is expected is a type error. They remain plain UUID strings at runtime. A `SessionId` is
left unbranded to interoperate with the existing `SessionRecord`.

## Fable / native-default-Claude safety

Cyberdeck separates explicit model selection from autonomous delegation authority:

- **Live Claude launch boundary** (`evaluateClaudeLaunchSafety`): an omitted model is unsafe and
  fails with `CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL`. Any explicitly selected model, including
  Fable, can proceed through an operator-owned start path.
- **Autonomous worker boundary** (`AgentControlService.startWorker`): an explicit Fable request
  additionally requires `worker.start.fable` in the bound orchestrator's capability grant. The
  request fails before session/process creation when that grant is absent. Nothing else is gated
  here: no provider is refused for being itself, so a dispatch that follows the advertised capability
  catalog cannot be denied for a reason that catalog never stated (MIK-96).
- **Operator provenance**: direct Fleet/CLI/broker starts and orchestrator binding changes are
  operator control paths. The MCP worker path can consume a grant but exposes no method or request
  field for minting one, so an orchestrator cannot self-authorize.

The grant is durable on the append-only orchestrator binding and scoped identically to
`worker.start`. Disabling it affects future starts only; already-created sessions keep their normal
lifecycle and are never killed as a side effect.

## Ownership boundaries

| Area | Owner |
|------|-------|
| `src/domain/**`, `src/protocol/**`, `src/broker/**`, `src/config.ts`, persistence/recovery contracts | Agent A (control plane) |
| `src/providers/**`, `src/runtime/**`, `src/client/**`, `src/tmux/**`, dashboard/cockpit, provider-facing CLI UX, concrete dispatch/PTY adapters | Agent B (adapters/presentation) |
| Live broker/provider/tmux acceptance, both mandatory gates | Human operator (serialized, one at a time) |

A1 froze the shared ports (`JobDispatchAdapter`, `ProviderRegistry`) and registration seam. B1
supplied read-only capability probes and deterministic fixtures. A2 implemented the concrete
control-plane registry/service and canonicalized the evidence-backed planned ids; B2 consumes those
extension points and owns Claude launch-safety wiring at the real spawn boundary. No completed step
claims a B-owned production adapter exists yet.

## Allowed dependency direction

```
                 zod + node stdlib
                        ▲
                        │  (only)
                   src/domain/**            ← control-plane contracts, ports, pure guards
                        ▲
        ┌───────────────┼───────────────────────────┐
        │               │                            │
  src/broker/**   persistence/recovery        adapters (src/providers/**, src/runtime/**)
  control plane   (Agent A, later)            implement domain ports (Agent B)
        ▲                                            ▲
        └──────────────── presentation ─────────────┘
             (src/client/**, src/tmux/**, CLI — Agent B)
```

- `src/domain/**` depends only on `zod` and the Node standard library. It never imports broker,
  persistence, adapter, or presentation code.
- The broker/control plane and the future persistence layer depend on domain, not the reverse.
- Adapters (provider dispatch/PTY) depend on domain **ports** and are injected into the broker;
  the broker does not import concrete adapters.
- Presentation (CLI, tmux, dashboard) depends on the client/broker protocol, never on domain
  internals directly beyond the shared schemas.

## A3 durability boundary

Bounded jobs, terminal results, usage, idempotency keys, lineage, and report-back state are rebuilt
from a validated append-only store at broker startup. Unverifiable nonterminal work becomes
`interrupted`; it is never automatically redispatched. Live PTYs remain outside that boundary and
are not reconstructed. Structured artifact bytes and metadata live in a separate atomic,
content-addressed store. See
[`persistence-and-recovery.md`](persistence-and-recovery.md) for the file layout, corruption rules,
restart mapping, and artifact integrity guarantees.

## A4 App Server and lease boundary

Codex App Server is an explicit Codex job transport behind the unchanged `JobDispatchAdapter` port,
not a route or fallback. Durable canonical-path leases provide read-only sharing, exclusive
workspace-write ownership, expiry, heartbeat, and monotonically fenced replacement. Startup treats
unverifiable held leases as blocking orphans and never performs Git cleanup. Exact protocol and
operations behavior is documented in
[`app-server-and-worktree-leases.md`](app-server-and-worktree-leases.md).

## A5 admission, budget, and reconciliation boundary

A5 adds the enforcement layer over the A1 declarations without widening the shared ports. Admission
reserves exactly one slot per job before dispatch and releases it exactly once on every terminal or
failed-to-launch path, ordered deterministically and starvation-resistantly; capacity influences
only *when* a job runs, never *which* provider serves it, and never promotes an omitted Claude model
into a launch. Budgets are per job-tree scopes measured only from data Cyberdeck holds
(admitted jobs, elapsed time, reported tokens, persisted artifact bytes); unreported usage stays
unknown and makes a declared token ceiling fail closed. Reconciliation quarantines unverifiable
in-flight work, fences only provably expired leases, and reports orphaned runtimes/leases/artifacts
and pending report-backs as non-destructive findings requiring explicit operator action. Startup
recovers and reconciles before opening admission; shutdown closes admission before draining. Full
detail is in [`concurrency-budgets-and-reconciliation.md`](concurrency-budgets-and-reconciliation.md).

A5 also completes the neutral backend composition: the A4 `codex` App Server adapter and the B-owned
`claude`, `cursor`, and `antigravity` dispatch adapters are registered unmodified through the frozen
port, and `control.queue` / `control.budget` / `control.reconciliation` / `job.reportBacks` expose
structured control-plane state. Presentation of any of it remains Agent B's B5 work.

The A1 `PhaseOneConfig` was renamed to `BrokerRuntimeConfig` (`src/config.ts`) as the scoped cleanup
the plan deferred to A5; it now carries the concurrency and budget declarations alongside the
Phase 1 session limits. The B-facing integration test `tests/integration/session-lifecycle.test.ts`
was updated in the same commit as a single mechanical import/name change — see the B5 handoff note.

Within domain, the contract module dependency direction is:
`control-plane → provider-registration`, `artifact → control-plane`,
`job → {control-plane, provider-registration, session, artifact}`,
`delegation → {control-plane, job}`, `dispatch → {control-plane, provider-registration, job}`,
`budget → {control-plane, provider-registration}`, `lease → control-plane`. There are no cycles.
