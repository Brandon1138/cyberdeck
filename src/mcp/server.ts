import { continuityToolRequest } from "./continuity-tool-routing.js";
import { STRIGOI_TOOLS } from "./strigoi-tools.js";
import { NOTIFICATION_TOOLS } from "./notification-tools.js";
import { pendingNotice } from "./optional-notice.js";
import { ATTENTION_TOOLS } from "./attention-tools.js";
import { managedCursorPermissionsSchema, workerBudgetInputSchema, workerWorkspaceInputSchema, scoutBriefInputSchema } from "./worker-input-schemas.js";
import { createInterface } from "node:readline";
import {
  DEFAULT_THREAD_PAGE,
  DEFAULT_WAIT_SECONDS,
  MAX_FANOUT_BATCH,
  MAX_THREAD_PAGE,
  MAX_WAIT_SECONDS,
  MAX_WAIT_SEGMENT_SECONDS,
} from "../limits.js";
import type { Readable, Writable } from "node:stream";
import { CANONICAL_PROVIDER_IDS } from "../domain/provider-registration.js";
import { diagnoseAgent } from "../orchestration/agent-diagnostics.js";
import { ORCHESTRATOR_CATALOG } from "../orchestration/orchestrator-catalog.js";
import { PEER_BRIEF_MAX_CHARS } from "../orchestration/orchestrator-peer-service.js";
import { readWorkerCapabilities } from "../orchestration/worker-capabilities.js";
import { CYBERDECK_VERSION } from "../broker/version.js";
import { callerDeadline } from "../orchestration/caller-deadline.js";

/** The providers the orchestrator catalog can host the Cyberdeck MCP server in. */
const ORCHESTRATOR_PROVIDER_IDS = ORCHESTRATOR_CATALOG.map(({ provider }) => provider);

export interface McpBrokerTransport {
  request<T = unknown>(method: string, params: unknown, options?: { timeoutMs: number }): Promise<T>;
  requestWithDeadline?<T = unknown>(method: string, params: unknown, timeoutMs: number): Promise<T>;
}

function boundedRequest<T>(transport: McpBrokerTransport, method: string, params: unknown, timeoutMs: number): Promise<T> {
  return transport.requestWithDeadline === undefined ? transport.request<T>(method, params)
    : transport.requestWithDeadline<T>(method, params, timeoutMs);
}

/**
 * Claude Code exports the live conversation UUID into every MCP subprocess it spawns (measured
 * against 2.1.220). It is the only conversation identity the harness exposes: `initialize` carries
 * `clientInfo` alone, `tools/call` carries no session `_meta`, and MCP has no "conversation
 * changed" notification, so a server cannot re-read this value later in its own lifetime.
 */
const CONVERSATION_ENV_VAR = "CLAUDE_CODE_SESSION_ID";

const DRIFT_NOTE =
  "This MCP server was spawned for a different conversation than the one now calling it, which is what /clear produces. Cyberdeck binds the session, not the conversation, so the capability grant is unaffected — but a stale conversation is worth knowing about when results look wrong.";

export interface McpActorIdentity {
  /** The Cyberdeck session this server acts for, fixed at spawn by `--actor-session`. */
  actorSessionId: string;
  /** The provider conversation the server was spawned into, when the harness exposes one. */
  launchConversationId?: string;
  /** Reported verbatim in every failure so an operator can check the broker directly. */
  brokerSocketPath?: string;
}

export interface McpServerContext {
  identity: McpActorIdentity;
  /** Absent when the broker socket could not be reached; every tool then fails by name. */
  transport?: McpBrokerTransport;
  brokerUnavailable?: string;
}

function workerEventProperties(): Record<string, unknown> {
  return {
    eventId: { type: "string", minLength: 1, maxLength: 256 },
    summary: { type: "string", minLength: 1 },
    severity: { type: "string", enum: ["info", "warning", "error", "critical"] },
    interventionRequired: { type: "boolean" },
    structuredFacts: { type: "object", additionalProperties: true },
    evidenceRefs: { type: "array", items: { type: "string" } },
    changedAssumptions: { type: "array", items: { type: "string" } },
    recommendedAction: { type: "string" },
    continuation: {
      type: "string",
      enum: ["continuing", "blocked", "paused", "awaiting-response"],
    },
  };
}

/** Raised for a failure the server itself diagnosed, before or instead of a broker round trip. */
export class McpToolError extends Error {
  constructor(readonly code: string, message: string) {
    super(message);
    this.name = "McpToolError";
  }
}

const REMEDIES: Record<string, string> = {
  WORKER_ROLE_REQUIRED:
    "This reporting tool is worker-only. Orchestrators, including peers, report through their canonical reply; no binding or grant change is needed.",
  CONTROL_PLANE_TIMEOUT:
    "The caller deadline expired, not the operation. Worker state and mutation outcome remain unknown. Reconcile the original messageId or mutationId before retrying; never resend ambiguous provider input.",
  CYBERDECK_BROKER_UNREACHABLE:
    "The Cyberdeck broker is not accepting connections. Start it with `cyberdeck up`, then reconnect this server with /mcp.",
  ACTOR_NOT_AUTHORIZED:
    "This session holds no Cyberdeck orchestrator binding. Call cyberdeck_diagnose for the exact state, or relaunch the orchestrator through Cyberdeck.",
  ACTOR_BINDING_ORPHANED:
    "This server's scope has been rebound to a different session. Cyberdeck will not transfer the grant, because inheriting a successor's capabilities would widen this session's authority. Relaunch this orchestrator through Cyberdeck.",
  CAPABILITY_DENIED:
    "The bound grant does not cover this call. Call cyberdeck_diagnose to see the scope and capabilities actually held.",
  STALE_THREAD_CURSOR:
    "Continue from the cursor the previous read returned instead of rereading from zero.",
  STALE_SCOUT_ARTIFACT_CURSOR:
    "Continue from the nextByte cursor returned by the previous Scout artifact read.",
  SCOUT_EGRESS_NOT_GRANTED:
    "An operator must grant this exact Git repository root with `cyberdeck scout-egress on --root <repo>`; an Orc cannot grant itself source egress.",
  TRANSFER_TARGET_UNBOUND:
    "The transfer target holds no stable orchestrator binding, so it cannot receive the lease. Bind it through Cyberdeck first, then retry the transfer.",
};

export function resolveLaunchConversationId(
  env: NodeJS.ProcessEnv = process.env,
): string | undefined {
  const value = env[CONVERSATION_ENV_VAR];
  return value === undefined || value.trim() === "" ? undefined : value;
}

interface JsonRpcRequest {
  jsonrpc: "2.0";
  id?: string | number;
  method: string;
  params?: Record<string, unknown>;
}

const TOOLS = [
  {
    name: "cyberdeck_diagnose",
    description: "Check live identity, broker reachability, binding and conversation drift. Use first for missing or failing tools. No grant required.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
  },
  {
    name: "cyberdeck_signal_exception",
    description: "Submit an idempotent EXCEPTION event. Returns compact ack only; worker continues unless continuation says otherwise.",
    inputSchema: {
      type: "object",
      properties: workerEventProperties(),
      required: ["summary"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_report_progress",
    description: "Submit coalescible worker progress. Reuse eventId only for exact retries.",
    inputSchema: {
      type: "object",
      properties: workerEventProperties(),
      required: ["summary"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_signal_risk",
    description: "Submit a bounded RISK event and receive compact ack only.",
    inputSchema: {
      type: "object",
      properties: workerEventProperties(),
      required: ["summary"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_request_decision",
    description: "Submit blocking DECISION_REQUEST with structured awaiting-response state.",
    inputSchema: {
      type: "object",
      properties: {
        ...workerEventProperties(),
        interventionRequired: { type: "boolean", const: true, default: true },
        continuation: { type: "string", const: "awaiting-response", default: "awaiting-response" },
      },
      required: ["summary"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_respond_checkpoint",
    description: "Answer one delivered checkpoint through worker event channel using its correlationId.",
    inputSchema: {
      type: "object",
      properties: {
        ...workerEventProperties(),
        correlationId: { type: "string", minLength: 1, maxLength: 256 },
      },
      required: ["summary", "correlationId"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_provider_capabilities",
    description: "Return Cyberdeck's authoritative worker model IDs, effort values, and launch notes, read from the provider CLIs themselves. Use this instead of inspecting repository source or guessing aliases. Each entry carries `source`: `provider-query` with `observedAt` is what the provider offers now; `fallback-catalog` with `fallbackReason` is a stored snapshot served because that provider could not be asked.",
    inputSchema: {
      type: "object",
      properties: {
        provider: { type: "string", enum: [...CANONICAL_PROVIDER_IDS] },
      },
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_orchestrator_inspect",
    description: "Inspect another Cyberdeck Orc by durable session identity before any stop request. Returns provider/lifecycle state, process generation, binding, broker ownership, and child-worker impact. A null heartbeat is unknown, never evidence that a live target is stale.",
    inputSchema: {
      type: "object",
      properties: {
        targetSessionId: { type: "string" },
      },
      required: ["targetSessionId"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_orchestrator_answer_modal",
    description: "Answer a blocking startup prompt on a bound orchestrator within your thread.enqueue scope. Inspect its truth.modal first, then pass that exact fingerprint and one enumerated answer id. Uses the same repository and modal-answer policy as workers, rechecks the dialog before pressing, and audits the actor and choice. Hook reviews offer only continue-without-hooks; hook trust is never answerable. Returns PRESSED, MODAL_NOT_PRESENT, MODAL_UNRECOGNIZED, MODAL_MISMATCH, MODAL_ANSWER_UNSUPPORTED, MODAL_POLICY_DENIED, or DENIED.",
    inputSchema: {
      type: "object",
      properties: {
        targetSessionId: { type: "string", format: "uuid" },
        fingerprint: { type: "string", minLength: 8, maxLength: 64 },
        answer: { type: "string", minLength: 1, maxLength: 64, description: "Use an id from truth.modal.answers, such as trust, decline, continue-without-permissions, or continue-without-hooks. Never a key or label." },
        reason: { type: "string", minLength: 1, maxLength: 500 },
      },
      required: ["targetSessionId", "fingerprint", "answer", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_orchestrator_stop",
    description: "Request a broker-mediated graceful stop of an inspected stale or failed Orc. Requires the exact generation returned by inspect and never stops child workers. Healthy live Orcs return APPROVAL_REQUIRED; non-terminal children return REQUIRES_HANDOFF.",
    inputSchema: {
      type: "object",
      properties: {
        targetSessionId: { type: "string" },
        expectedGeneration: { type: "integer", minimum: 1 },
        reason: { type: "string", minLength: 1, maxLength: 500 },
      },
      required: ["targetSessionId", "expectedGeneration", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_orchestrator_create",
    description: "Start a peer orchestrator and return its sessionId. Ask the operator first: every create needs their express approval from your current conversation, quoted verbatim in approval.quote; without it the call returns APPROVAL_REQUIRED. The peer receives your grant unchanged and may create peers under the same rule; a workspace caller may only create in its own cwd. The peer launches detached; Claude and Antigravity peers carry Remote Control and a Codex peer its remote app-server so the operator can open them from their phone; a Cursor peer has no phone surface. Refusals are outcomes: DENIED, APPROVAL_REQUIRED, SELECTION_UNSUPPORTED, LAUNCH_FAILED. An optional brief is enqueued as the peer's first instruction; reuse mutationId to retry idempotently.",
    inputSchema: {
      type: "object",
      properties: {
        provider: { type: "string", enum: [...ORCHESTRATOR_PROVIDER_IDS] },
        model: { type: "string", minLength: 1 },
        effort: { type: "string", enum: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"] },
        cwd: { type: "string", minLength: 1 },
        scope: { type: "string", enum: ["fleet", "workspace"], default: "fleet", description: "Control authority; independent of project placement." },
        projectRoot: { type: ["string", "null"], description: "Absolute repository root for a Project Orc, including work across its worktrees. Null places it in Fleet Orcs. Does not change permissions. Choose this explicitly when creating a project-specific Orc." },
        name: { type: "string", minLength: 1, maxLength: 120 },
        brief: { type: "string", minLength: 1, maxLength: PEER_BRIEF_MAX_CHARS },
        reason: { type: "string", minLength: 1, maxLength: 500 },
        mutationId: { type: "string", minLength: 1, maxLength: 200 },
        approval: {
          type: "object",
          properties: {
            kind: { type: "string", enum: ["per-create", "standing"] },
            quote: { type: "string", minLength: 1, maxLength: 500 },
            channel: { type: "string", enum: ["remote-control", "terminal", "fleet", "other"] },
            grantedAt: { type: "string", format: "date-time" },
          },
          required: ["kind", "quote", "channel"],
          additionalProperties: false,
        },
      },
      required: ["provider", "model", "cwd", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_orchestrator_force_stop",
    description: "Explicitly escalate a previously requested graceful Orc stop. Requires the same durable identity and observed generation; it is denied unless graceful stop is already pending. Child workers remain untouched.",
    inputSchema: {
      type: "object",
      properties: {
        targetSessionId: { type: "string" },
        expectedGeneration: { type: "integer", minimum: 1 },
        reason: { type: "string", minLength: 1, maxLength: 500 },
      },
      required: ["targetSessionId", "expectedGeneration", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_threads_list",
    description: `List worker threads visible to this Cyberdeck orchestrator, newest page first. Defaults to the status view (id, name, provider, executionState, attentionState), which is the cheap duplicate-safe liveness check; pass view "full" only when you need the whole record. Returns {threads, total, cursor, returned, nextCursor?}; page with cursor/limit (default ${DEFAULT_THREAD_PAGE}, max ${MAX_THREAD_PAGE}). Stays answerable while a wait is in flight. Every thread carries truth: the same worker state machine cyberdeck_workers_wait and cyberdeck_worker_events project from, so these three surfaces cannot disagree about whether a worker is working, blocked on a modal, holding unsent composer text, stalled, or terminal. truth.state is the answer to "what is this worker doing"; executionState and attentionState are process and UI facts underneath it. A thread stopped by a provider usage cap or an over-long prompt reads truth.state "provider-limit" and carries termination.kind.`,
    inputSchema: {
      type: "object",
      properties: {
        view: { type: "string", enum: ["status", "full"], default: "status" },
        limit: { type: "integer", minimum: 1, maximum: MAX_THREAD_PAGE, default: DEFAULT_THREAD_PAGE },
        cursor: { type: "integer", minimum: 0, default: 0 },
      },
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_thread_read",
    description: "Incrementally read semantic worker turns, not PTY write chunks. Carry both nextCursor and continuation; accept an unchanged cursor including zero. Concatenate fragment.json before interpreting events. When continuation is absent, acknowledge completion with the next request's afterCursor set to nextCursor. On STALE_THREAD_DETAIL, discard partial reconstruction and restart from the cursor before that event without continuation. Older brokers may return complete events instead. Prefer cyberdeck_workers_wait.",
    inputSchema: {
      type: "object",
      properties: {
        sessionId: { type: "string" },
        afterCursor: { type: "integer", minimum: 0 },
        maxBytes: { type: "integer", minimum: 1024, maximum: 65536, default: 16384 },
        continuation: { type: "object", properties: {
          eventId: { type: "string" }, cursor: { type: "integer", minimum: 1 },
          byteOffset: { type: "integer", minimum: 1 }, digest: { type: "string", pattern: "^[a-f0-9]{64}$" },
        }, required: ["eventId", "cursor", "byteOffset", "digest"], additionalProperties: false },
        limit: { type: "integer", minimum: 1, maximum: 100, default: 1 },
      },
      required: ["sessionId", "afterCursor"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_scout_read",
    description:
      "Read a bounded durable Scout artifact by byte cursor. Prefer card, then evidence; use trace only for provider/transport debugging. Continue from nextByte and never reread zero. complete means current EOF; stable says the Scout can no longer append.",
    inputSchema: {
      type: "object",
      properties: {
        sessionId: { type: "string" },
        artifact: { type: "string", enum: ["card", "evidence", "trace"] },
        afterByte: { type: "integer", minimum: 0 },
        maxBytes: {
          type: "integer",
          minimum: 256,
          maximum: 64 * 1024,
          default: 16 * 1024,
        },
      },
      required: ["sessionId", "artifact", "afterByte"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_worker_start",
    description: "Start one explicit worker and return sessionId/completionTarget. Set profile scout with cwd plus structured brief for enforced Tier 1 Cursor Composer read-only inspection; provider/model/sandbox/approval are then resolved by Cyberdeck. Otherwise use exact IDs: Codex gpt-5.6-luna|terra|sol; Claude haiku|sonnet|opus|fable; Cursor composer; Antigravity gemini-3.6-flash-low|medium|high with matching effort. Standard Cursor workers use workspace-write and Run Everything. Orchestrator spawns default to the operator's caveman-workers box preference; pass workerMode \"normal\" to opt this one spawn out (e.g. a research worker you want eloquent). Prefer cyberdeck_workers_start for fan-out, then cyberdeck_workers_wait.",
    inputSchema: {
      type: "object",
      properties: {
        profile: { type: "string", enum: ["scout"] },
        provider: { type: "string", enum: [...CANONICAL_PROVIDER_IDS] },
        model: { type: "string" },
        effort: { type: "string", enum: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"] },
        cwd: { type: "string" },
        sandbox: { type: "string", enum: ["read-only", "workspace-write"] },
        executor: { type: "string", enum: ["host", "orbstack-container"] },
        executionProfile: { type: "string", maxLength: 64 },
        approvalMode: { type: "string", enum: ["prompt", "auto"] },
        prompt: { type: "string" },
        workspace: workerWorkspaceInputSchema(),
        budget: workerBudgetInputSchema(),
        brief: scoutBriefInputSchema(),
        leasePolicy: {
          type: "string",
          enum: ["expire-and-discard", "orphan-for-adoption"],
        },
        name: { type: "string" },
        workerMode: { type: "string", enum: ["normal", "caveman"] },
      },
      required: ["cwd"],
      oneOf: [
        {
          required: ["provider", "prompt"],
          ...managedCursorPermissionsSchema,
          not: { anyOf: [{ required: ["profile"] }, { required: ["brief"] }, { required: ["leasePolicy"] }] },
        },
        {
          required: ["profile", "brief"],
          properties: { profile: { const: "scout" } },
          not: {
            anyOf: ["provider", "model", "effort", "sandbox", "approvalMode", "prompt", "workspace", "workerMode", "budget"]
              .map((field) => ({ required: [field] })),
          },
        },
      ],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workers_start",
    description: `Start up to ${MAX_FANOUT_BATCH} explicitly selected workers in one compact call. Each result is independently ok/error and successful results include sessionId plus completionTarget for cyberdeck_workers_wait. Standard Cursor workers use workspace-write and Run Everything. Orchestrator spawns default to the operator's caveman-workers box preference; set workerMode "normal" on any worker to opt that one spawn out.`,
    inputSchema: {
      type: "object",
      properties: {
        workers: {
          type: "array",
          minItems: 1,
          maxItems: MAX_FANOUT_BATCH,
          items: {
            type: "object",
            properties: {
              profile: { type: "string", enum: ["scout"] },
              provider: { type: "string", enum: [...CANONICAL_PROVIDER_IDS] },
              model: { type: "string" },
              effort: { type: "string", enum: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"] },
              cwd: { type: "string" },
              sandbox: { type: "string", enum: ["read-only", "workspace-write"] },
        executor: { type: "string", enum: ["host", "orbstack-container"] },
        executionProfile: { type: "string", maxLength: 64 },
              approvalMode: { type: "string", enum: ["prompt", "auto"] },
              prompt: { type: "string" },
              workspace: workerWorkspaceInputSchema(),
              budget: workerBudgetInputSchema(),
              brief: scoutBriefInputSchema(),
              leasePolicy: {
                type: "string",
                enum: ["expire-and-discard", "orphan-for-adoption"],
              },
              name: { type: "string" },
              workerMode: { type: "string", enum: ["normal", "caveman"] },
            },
            required: ["cwd"],
            oneOf: [
              {
                required: ["provider", "prompt"],
                ...managedCursorPermissionsSchema,
                not: { anyOf: [{ required: ["profile"] }, { required: ["brief"] }, { required: ["leasePolicy"] }] },
              },
              {
                required: ["profile", "brief"],
                properties: { profile: { const: "scout" } },
                not: {
                  anyOf: ["provider", "model", "effort", "sandbox", "approvalMode", "prompt", "workspace", "workerMode", "budget"]
                    .map((field) => ({ required: [field] })),
                },
              },
            ],
            additionalProperties: false,
          },
        },
      },
      required: ["workers"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workers_wait",
    description: `Idle inside Cyberdeck until all named workers complete, need input, fail, or the timeout expires; returns deterministic head-preserving semantic results and never raw PTY transcripts. Set settleOnIntervention to return early with wait.state "intervention-required" and bounded summaries when an awaited worker emits EXCEPTION or DECISION_REQUEST. One call blocks at most ${MAX_WAIT_SEGMENT_SECONDS}s so it always returns before an MCP client abandons it; a longer timeoutSeconds is honored across segments. Read wait.state: "settled" (every target terminal), "intervention-required" (opt-in bounded event settlement), "timed-out" (your whole timeoutSeconds elapsed), or "incomplete" (segment boundary — call again with wait.resume.waitId and the same targets). Completed results are idempotent: re-waiting the same sessionId and completionTarget replays the recorded result with retrieval "replay", which proves the work already ran and no duplicate worker is needed. A target settles only from the canonical turn for that ordinal: a turn that finished before the instruction was written can never settle it, and a composer holding unsent text is not a completed turn. Each result carries truth (the one worker state machine every surface projects from — working, blocked-modal, blocked-composer, idle, stalled, provider-limit, errored, stopped, exited, failed), completedTurns, and canonicalTurns (how many of those turns had a provider transcript behind them rather than a terminal scrape). status "provider-limit" is terminal and means the provider stopped itself on a usage cap or an over-long prompt; the process may still be alive, so it still has to be stopped.`,
    inputSchema: {
      type: "object",
      properties: {
        waitId: { type: "string" },
        targets: {
          type: "array",
          minItems: 1,
          maxItems: MAX_FANOUT_BATCH,
          items: {
            type: "object",
            properties: {
              sessionId: { type: "string" },
              completionTarget: { type: "integer", minimum: 1, default: 1 },
            },
            required: ["sessionId", "completionTarget"],
            additionalProperties: false,
          },
        },
        timeoutSeconds: {
          type: "integer",
          minimum: 1,
          maximum: MAX_WAIT_SECONDS,
          default: DEFAULT_WAIT_SECONDS,
        },
        maxResultChars: { type: "integer", minimum: 200, maximum: 4000, default: 1200 },
        settleOnIntervention: { type: "boolean", default: false },
      },
      required: ["targets"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_thread_message",
    description: "Queue one complete instruction for a worker. Optional messageId must be an RFC 9562 UUID with the standard variant (for example a UUID v4); omit it to let the broker generate one. Human control always has priority. Returns the instruction record; read its status. \"accepted\" means the broker holds it and has not tried yet; \"queued\" means delivery was attempted and refused at an unsafe boundary (holdReason: provider-starting, provider-modal, composer-occupied, provider-busy, human-controller, worker-terminal) and it will be retried automatically at the next safe one; \"rendered\" means the bytes are in the provider's input surface and expectedTurn names the turn that will answer it — it is NOT proof the provider took them; \"submitted\"/\"acknowledged\" mean the provider was observed consuming the payload; \"completed\" means the canonical turn for expectedTurn finished; \"undelivered\" means the worker reached a terminal state with the payload still unconsumed. There is no \"delivered\": never treat a return from this tool as proof the worker ran anything. To confirm the work, wait on expectedTurn with cyberdeck_workers_wait.",
    inputSchema: {
      type: "object",
      properties: {
        targetSessionId: { type: "string" },
        message: { type: "string" },
        messageId: { type: "string", format: "uuid", description: "Optional RFC 9562 UUID with standard variant; omit to generate one." },
      },
      required: ["targetSessionId", "message"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_lease",
    description: "Control worker leases. Outcome codes per worker: ACQUIRED, ALREADY_CONTROLLED, LEASE_CONFLICT (carries currentController and leaseExpiresAt), ORPHANED, NOT_ELIGIBLE, WORKER_TERMINAL, OWNERSHIP_LOST, RELEASED, TRANSFERRED. Retries with the same mutationId are idempotent. Recovery: {action:adopt, scope:all-eligible, preview:true} lists what is adoptable and what is blocked and changes nothing; preview:false adopts the eligible set all-or-nothing.",
    inputSchema: {
      type: "object",
      properties: {
        action: { type: "string", enum: ["acquire", "renew", "release", "transfer", "adopt"] },
        scope: { type: "string", enum: ["worker", "wave", "all-eligible"] },
        workerId: { type: "string", description: "Required for scope worker." },
        waveId: { type: "string", description: "Required for scope wave." },
        newControllerSessionId: { type: "string", description: "Required for transfer." },
        reason: { type: "string", minLength: 1, maxLength: 500, description: "Audited verbatim." },
        mutationId: { type: "string", description: "Reuse to retry a call idempotently." },
        preview: { type: "boolean", default: false, description: "Plan only; acquire and adopt." },
      },
      required: ["action", "scope", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_worker_ctl",
    description: "Act on a worker you hold the lease for. stop: graceful then force (force requires a prior graceful stop plus a grace period), sets a terminal state, never kills a PID. redirect: queue an instruction. request_checkpoint: ask for a correlated answer at the next turn boundary without cancelling the task; decisionGate:true also pauses before the next irreversible step. answer_modal: press one enumerated answer from a blocked-modal descriptor (fingerprint + answer id); needs an operator grant; returns MODAL_NOT_PRESENT, MODAL_UNRECOGNIZED, MODAL_MISMATCH, MODAL_ANSWER_UNSUPPORTED, or MODAL_POLICY_DENIED. Authority failures: NOT_CONTROLLER, OWNERSHIP_LOST, LEASE_EXPIRED, WORKER_TERMINAL, SUBJECT_NOT_FOUND, DENIED.",
    inputSchema: {
      type: "object",
      properties: {
        action: { type: "string", enum: ["stop", "redirect", "request_checkpoint", "answer_modal"] },
        workerId: { type: "string" },
        reason: { type: "string", minLength: 1, maxLength: 500 },
        mode: { type: "string", enum: ["graceful", "force"], default: "graceful" },
        instruction: { type: "string", description: "Required for redirect." },
        messageId: { type: "string", format: "uuid", description: "Optional RFC 9562 UUID with standard variant; omit to generate one." },
        correlationId: { type: "string", description: "Required for request_checkpoint." },
        focus: { type: "string" },
        question: { type: "string" },
        decisionGate: { type: "boolean", default: false },
        fingerprint: {
          type: "string",
          description: "Required for answer_modal: the modal descriptor fingerprint you read from worker truth. The press refuses if the dialog changed since.",
        },
        answer: {
          type: "string",
          description: "Required for answer_modal: one id from truth.modal.answers, such as trust, decline, continue-without-permissions, or continue-without-hooks. Hook trust is never answerable. Never a key, label, or free text.",
        },
      },
      required: ["action", "workerId", "reason"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_worker_events",
    description: "Read bounded worker events after a cursor, plus current per-worker state. Also returns at most one oldest pending directed handoff. Handoffs replay until a later poll passes that handoffId in acknowledgeHandoffIds; acknowledge only after receiving it. A lost response therefore leaves its directive pending. Continue events from nextCursor; handoffsHaveMore means poll again after acknowledging the current handoff.",
    inputSchema: {
      type: "object",
      properties: {
        cursor: { type: "integer", minimum: 0, default: 0 },
        limit: { type: "integer", minimum: 1, maximum: 50, default: 20 },
        workerId: { type: "string" },
        waveId: { type: "string" },
        kinds: {
          type: "array",
          items: { type: "string", enum: ["EXCEPTION", "PROGRESS", "CHECKPOINT", "RISK", "DECISION_REQUEST"] },
        },
        severities: {
          type: "array",
          items: { type: "string", enum: ["info", "warning", "error", "critical"] },
        },
        view: { type: "string", enum: ["active", "unresolved", "resolved", "all"], default: "active" },
        acknowledgeHandoffIds: {
          type: "array",
          items: { type: "string", format: "uuid" },
          minItems: 1,
          maxItems: 1,
          description: "Handoff IDs received on a prior poll and now durably acknowledged.",
        },
      },
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workflow_create",
    description: "Create an explicit bounded workflow. Only a bound orchestrator can do this.",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string" },
        participantSessionIds: { type: "array", items: { type: "string" } },
        limits: {
          type: "object",
          properties: {
            maxMessages: { type: "integer", minimum: 1, maximum: 1000 },
            maxTurns: { type: "integer", minimum: 1, maximum: 200 },
            maxHops: { type: "integer", minimum: 0, maximum: 50 },
          },
          additionalProperties: false,
        },
      },
      required: ["name", "participantSessionIds"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workflow_status",
    description: "List bounded workflows in which this agent is a participant.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
  },
  {
    name: "cyberdeck_workflow_changes",
    description: "Read workflow mailbox messages after a cursor without waking another agent.",
    inputSchema: {
      type: "object",
      properties: { runId: { type: "string" }, afterCursor: { type: "integer", minimum: 0 } },
      required: ["runId"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workflow_send",
    description: "Send a workflow message. wake defaults to false and must be explicit to prompt the target.",
    inputSchema: {
      type: "object",
      properties: {
        runId: { type: "string" },
        targetSessionId: { type: "string" },
        text: { type: "string" },
        wake: { type: "boolean", default: false },
        messageId: { type: "string", format: "uuid", description: "Optional RFC 9562 UUID with standard variant; omit to generate one." },
        causationId: { type: "string" },
      },
      required: ["runId", "targetSessionId", "text"],
      additionalProperties: false,
    },
  },
  {
    name: "cyberdeck_workflow_cancel",
    description: "Cancel a workflow owned by this orchestrator.",
    inputSchema: {
      type: "object",
      properties: { runId: { type: "string" } },
      required: ["runId"],
      additionalProperties: false,
    },
  },
  ...NOTIFICATION_TOOLS,
  ...ATTENTION_TOOLS,
  ...STRIGOI_TOOLS,
] as const;

const UNBOUND_WORKER_TOOLS = new Set<(typeof TOOLS)[number]["name"]>([
  "cyberdeck_diagnose", "cyberdeck_provider_capabilities", "cyberdeck_report_progress",
  "cyberdeck_request_decision", "cyberdeck_respond_checkpoint", "cyberdeck_signal_exception", "cyberdeck_signal_risk",
  // WorkflowService authorizes these by participation. Creation requires a bound Orc;
  // cancellation requires the owner, so neither belongs to a non-owner worker's surface.
  "cyberdeck_workflow_status", "cyberdeck_workflow_changes", "cyberdeck_workflow_send",
]);
const WORKER_REPORT_TOOLS = new Set<string>([
  "cyberdeck_report_progress", "cyberdeck_request_decision", "cyberdeck_respond_checkpoint",
  "cyberdeck_signal_exception", "cyberdeck_signal_risk",
]);
async function exposedTools(context: McpServerContext): Promise<readonly (typeof TOOLS)[number][]> {
  if (context.transport === undefined) return TOOLS;
  try {
    const actor = await callerDeadline(boundedRequest<unknown>(context.transport, "agent.actor.describe", { actorSessionId: context.identity.actorSessionId }, 1_000), 1_000, "Tool catalog identity");
    if (!isRecord(actor)) return TOOLS;
    // An Orc can start MCP before its activation append finishes. Do not narrow an unbound
    // or unknown Orc and strand its harness with a pre-grant catalog. Only known workers narrow.
    if (actor.status === "unbound" && actor.sessionKind === "worker") {
      return TOOLS.filter((tool) => UNBOUND_WORKER_TOOLS.has(tool.name));
    }
    if (actor.sessionKind === "orchestrator") return TOOLS.filter((tool) => !WORKER_REPORT_TOOLS.has(tool.name));
  } catch { /* Recovery on an unavailable or older broker retains the universal catalog. */ }
  return TOOLS;
}

/** JSON Schema mirror of `WorkerBudgetDeclarationSchema` for MCP clients. */
export async function runMcpServer(
  context: McpServerContext,
  input: Readable = process.stdin,
  output: Writable = process.stdout,
): Promise<void> {
  const lines = createInterface({ input, crlfDelay: Infinity });
  // Requests are dispatched concurrently and answered by id. Serializing them made a long
  // cyberdeck_workers_wait block every later call on the same stdio pipe, so the documented status
  // fallback stalled for exactly as long as the wait it was supposed to explain.
  const inFlight = new Set<Promise<void>>();
  for await (const line of lines) {
    if (line.trim() === "") continue;
    let request: JsonRpcRequest;
    try {
      request = JSON.parse(line) as JsonRpcRequest;
    } catch {
      output.write(`${JSON.stringify(errorResponse(null, -32700, "Parse error"))}\n`);
      continue;
    }
    const pending = handleMcpRequest(context, request).then((response) => {
      if (response !== undefined) output.write(`${JSON.stringify(response)}\n`);
    });
    inFlight.add(pending);
    void pending.finally(() => inFlight.delete(pending));
  }
  await Promise.allSettled([...inFlight]);
}

export async function handleMcpRequest(
  context: McpServerContext,
  request: JsonRpcRequest,
): Promise<Record<string, unknown> | undefined> {
  if (request.id === undefined) return undefined;
  try {
    if (request.method === "initialize") {
      return success(request.id, {
        protocolVersion: "2025-03-26",
        capabilities: { tools: {} },
        serverInfo: { name: "cyberdeck", version: CYBERDECK_VERSION },
      });
    }
    if (request.method === "ping") return success(request.id, {});
    if (request.method === "tools/list") return success(request.id, { tools: await exposedTools(context) });
    if (request.method === "tools/call") {
      const name = request.params?.name;
      // The actor is the identity this server was launched for, never something a caller may
      // name: a peer handing in its creator's id would otherwise act with the creator's grant.
      const { actorSessionId: _suppliedActor, ...args } = isRecord(request.params?.arguments)
        ? request.params.arguments
        : {};
      const timeoutMs = name === "cyberdeck_workers_wait"
        ? Math.min(typeof args.timeoutSeconds === "number" ? args.timeoutSeconds : DEFAULT_WAIT_SECONDS, MAX_WAIT_SEGMENT_SECONDS) * 1_000 + 1_000
        : 15_000;
      const boundedContext = context.transport === undefined ? context : { ...context, transport: {
        request: <T = unknown>(method: string, params: unknown) => boundedRequest<T>(context.transport!, method, params, timeoutMs),
      } };
      const result = await callerDeadline(callTool(boundedContext, name, args), timeoutMs, String(name));
      const content: Array<Record<string, unknown>> = [
        { type: "text", text: JSON.stringify(result) },
      ];
      // A drifted conversation does not invalidate the grant, so the call still runs; it is
      // reported alongside the result rather than swallowed, because a silent ambiguous negative
      // is the failure this whole path exists to remove.
      const drift = conversationDrift(context.identity);
      if (drift !== undefined && name !== "cyberdeck_diagnose") {
        content.push({ type: "text", text: JSON.stringify({ cyberdeckWarning: drift }) });
      }
      const notice = await pendingNotice(context, name);
      if (notice !== undefined) {
        content.push({ type: "text", text: JSON.stringify({ cyberdeckNotice: notice }) });
      }
      return success(request.id, { content });
    }
    return errorResponse(request.id, -32601, `Method not found: ${request.method}`);
  } catch (error) {
    return success(request.id, toolFailure(context, error));
  }
}

/**
 * Every failure leaves through here with a machine-readable code, the identity the server is
 * acting under, and a remedy. An agent must be able to tell "broker down" from "orphaned scope"
 * from "wrong tool index" out of the response alone.
 *
 * The payload carries two independent contracts and neither subsumes the other. `error` answers
 * "who am I and what do I do about it" with the mapped Cyberdeck code and remedy. The
 * control-plane block below answers "what do I now know about my workers", and the answer is
 * nothing — so it reports the raw upstream code and holds `workerStateKnown` false.
 */
function toolFailure(context: McpServerContext, error: unknown): Record<string, unknown> {
  const code = failureCode(error);
  const drift = conversationDrift(context.identity);
  return {
    content: [{
      type: "text",
      text: JSON.stringify({
        error: {
          code,
          message: error instanceof Error ? error.message : String(error),
          remedy: REMEDIES[code]
            ?? "Call cyberdeck_diagnose for this server's live identity, broker state, and binding.",
          actorSessionId: context.identity.actorSessionId,
          ...(context.identity.brokerSocketPath === undefined
            ? {}
            : { brokerSocketPath: context.identity.brokerSocketPath }),
          ...(drift === undefined ? {} : { conversationDrift: drift }),
        },
        ...controlPlaneFailure(error),
      }),
    }],
    isError: true,
  };
}

function failureCode(error: unknown): string {
  if (
    typeof error === "object" && error !== null && "code" in error
    && typeof (error as { code?: unknown }).code === "string"
  ) {
    const code = (error as { code: string }).code;
    return code === "BROKER_DISCONNECTED" ? "CYBERDECK_BROKER_UNREACHABLE" : code;
  }
  return "CYBERDECK_TOOL_FAILED";
}

function conversationDrift(
  identity: McpActorIdentity,
): { code: string; actorSessionId: string; liveConversationId: string; note: string } | undefined {
  const live = identity.launchConversationId;
  // Cyberdeck launches Claude with `--session-id <session.id>`, so at spawn these are equal by
  // construction. Inequality means this server is serving a conversation Cyberdeck never bound.
  if (live === undefined || live === identity.actorSessionId) return undefined;
  return {
    code: "CYBERDECK_CONVERSATION_DRIFTED",
    actorSessionId: identity.actorSessionId,
    liveConversationId: live,
    note: DRIFT_NOTE,
  };
}

async function diagnose(context: McpServerContext): Promise<Record<string, unknown>> {
  const { identity } = context;
  const drift = conversationDrift(identity);
  const transport = context.transport;
  const { actor, brokerError, brokerStatus, remedy, status } = await diagnoseAgent({
    actorSessionId: identity.actorSessionId,
    conversationDrifted: drift !== undefined,
    ...(context.brokerUnavailable === undefined
      ? {}
      : { brokerUnavailable: context.brokerUnavailable }),
    ...(transport === undefined
      ? {}
      : {
        describeActor: (actorSessionId: string) => transport.request("agent.actor.describe", {
          actorSessionId,
        }),
      }),
  });
  return {
    server: { name: "cyberdeck", version: CYBERDECK_VERSION, pid: process.pid },
    status,
    actorSessionId: identity.actorSessionId,
    conversation: {
      launchConversationId: identity.launchConversationId ?? null,
      matchesActorSession: drift === undefined,
      ...(drift === undefined ? {} : { note: DRIFT_NOTE }),
    },
    broker: {
      socketPath: identity.brokerSocketPath ?? null,
      reachable: brokerStatus !== "unreachable",
      ...(brokerStatus === "outdated" ? { outdated: true } : {}),
      ...(brokerError === undefined ? {} : { error: brokerError }),
    },
    actor: actor ?? null,
    remedy,
  };
}

/**
 * A failed call says nothing about the workers themselves, so it is reported as its own class.
 * `worker still active` and `normal wait timeout` are ordinary results carrying wait.state; only a
 * control-plane failure arrives here, and it must never be mistaken for either.
 *
 * The code here is the raw upstream one, deliberately unmapped: `error.code` alongside it already
 * carries the Cyberdeck-facing translation, and flattening the two loses the distinction between
 * what the broker said and what the agent should do about it.
 */
function controlPlaneFailure(error: unknown): Record<string, unknown> {
  const code = typeof error === "object" && error !== null && "code" in error
    && typeof (error as { code: unknown }).code === "string"
    ? (error as { code: string }).code
    : "CONTROL_PLANE_FAILURE";
  return {
    failure: {
      kind: "control-plane",
      code,
      message: error instanceof Error ? error.message : String(error),
    },
    workerStateKnown: false,
    guidance: "Worker state is unknown. Call cyberdeck_threads_list, or re-wait the same sessionId and completionTarget, before starting any replacement worker.",
  };
}

async function callTool(
  context: McpServerContext,
  name: unknown,
  args: Record<string, unknown>,
): Promise<unknown> {
  // Answered before any gate: the one tool whose job is to explain why the others cannot run.
  if (name === "cyberdeck_diagnose") return diagnose(context);
  // Also answered before the gate. What models exist is knowable without a broker, and an
  // orchestrator that cannot reach one still needs a list to plan against — served explicitly as
  // the stand-in it is rather than as the providers' present tense.
  if (name === "cyberdeck_provider_capabilities") {
    const provider = typeof args.provider === "string" ? args.provider : undefined;
    const transport = context.transport;
    return readWorkerCapabilities({
      ...(provider === undefined ? {} : { provider }),
      ...(context.brokerUnavailable === undefined
        ? {}
        : { brokerUnavailable: context.brokerUnavailable }),
      ...(transport === undefined
        ? {}
        : {
          requestCapabilities: (requestedProvider?: string) => transport.request(
            "worker.capabilities",
            { ...(requestedProvider === undefined ? {} : { provider: requestedProvider }) },
          ),
        }),
    });
  }
  const transport = context.transport;
  if (transport === undefined) {
    throw new McpToolError(
      "CYBERDECK_BROKER_UNREACHABLE",
      context.brokerUnavailable
        ?? `Cyberdeck broker is unreachable${context.identity.brokerSocketPath === undefined ? "" : ` at ${context.identity.brokerSocketPath}`}`,
    );
  }
  const actorSessionId = context.identity.actorSessionId;
  const continuity = continuityToolRequest(name, args, actorSessionId);
  if (continuity) return transport.request(continuity.method, continuity.params);
  if (name === "cyberdeck_signal_exception") {
    return transport.request("worker.event.submit", {
      kind: "EXCEPTION",
      severity: "error",
      interventionRequired: false,
      continuation: "continuing",
      ...args,
      workerId: actorSessionId,
    });
  }
  if (name === "cyberdeck_report_progress") {
    return transport.request("worker.event.submit", {
      kind: "PROGRESS",
      severity: "info",
      interventionRequired: false,
      continuation: "continuing",
      ...args,
      workerId: actorSessionId,
    });
  }
  if (name === "cyberdeck_signal_risk") {
    return transport.request("worker.event.submit", {
      kind: "RISK",
      severity: "warning",
      interventionRequired: false,
      continuation: "continuing",
      ...args,
      workerId: actorSessionId,
    });
  }
  if (name === "cyberdeck_request_decision") {
    return transport.request("worker.event.submit", {
      kind: "DECISION_REQUEST",
      severity: "warning",
      ...args,
      workerId: actorSessionId,
      interventionRequired: true,
      continuation: "awaiting-response",
    });
  }
  if (name === "cyberdeck_respond_checkpoint") {
    const { correlationId, ...event } = args;
    return transport.request("worker.event.submit", {
      kind: "CHECKPOINT",
      severity: "info",
      interventionRequired: false,
      continuation: "continuing",
      ...event,
      workerId: actorSessionId,
      checkpointCorrelationId: correlationId,
    });
  }
  if (name === "cyberdeck_orchestrator_inspect") {
    return transport.request("agent.orchestrator.inspect", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_orchestrator_stop") {
    return transport.request("agent.orchestrator.stop", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_orchestrator_force_stop") {
    return transport.request("agent.orchestrator.forceStop", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_orchestrator_create") {
    return transport.request("agent.orchestrator.create", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_orchestrator_answer_modal") {
    return transport.request("agent.orchestrator.answerModal", { ...args, actorSessionId });
  }
  if (name === "cyberdeck_threads_list") {
    return transport.request("agent.thread.list", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_thread_read") {
    return transport.request("agent.thread.read", {
      actorSessionId,
      ...args,
      limit: args.limit ?? 1,
      maxBytes: args.maxBytes ?? 16 * 1024,
    });
  }
  if (name === "cyberdeck_scout_read") {
    return transport.request("agent.scout.read", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_worker_start") {
    return transport.request("agent.worker.start", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workers_start") {
    return transport.request("agent.worker.startMany", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workers_wait") {
    return transport.request("agent.worker.wait", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_thread_message") {
    return transport.request("agent.thread.enqueue", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_lease") {
    return transport.request("agent.lease.control", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_worker_ctl") {
    return transport.request("agent.worker.control", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_worker_events") {
    return transport.request("agent.worker.events", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workflow_create") {
    return transport.request("agent.workflow.create", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workflow_status") {
    return transport.request("agent.workflow.list", { actorSessionId });
  }
  if (name === "cyberdeck_workflow_changes") {
    return transport.request("agent.workflow.changes", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workflow_send") {
    return transport.request("agent.workflow.send", { actorSessionId, ...args });
  }
  if (name === "cyberdeck_workflow_cancel") {
    return transport.request("agent.workflow.cancel", { actorSessionId, ...args });
  }
  throw new Error(`Unknown Cyberdeck tool ${String(name)}`);
}

function success(id: string | number, result: unknown): Record<string, unknown> {
  return { jsonrpc: "2.0", id, result };
}

function errorResponse(id: string | number | null, code: number, message: string): Record<string, unknown> {
  return { jsonrpc: "2.0", id, error: { code, message } };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
