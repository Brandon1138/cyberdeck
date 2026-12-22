import { ProjectRootSchema } from "../domain/session.js";
import { admitted, type StrigoiAdmission } from "./strigoi-admission.js";
import { randomUUID } from "node:crypto";
import { z } from "zod";
import { grantAllows, type CyberdeckCapability } from "../domain/capability.js";
import type { BrokerEvent, BrokerEventType } from "../domain/events.js";
import type { InstructionRecord } from "../domain/instruction.js";
import {
  PeerApprovalSchema,
  orchestratorKey,
  peerGrantCapabilities,
  type CreatePeerOrchestratorRequest,
  type OrchestratorBinding,
  type OrchestratorScope,
} from "../domain/orchestrator.js";
import {
  ProviderIdSchema,
  ReasoningEffortSchema,
  type ProviderId,
  type SessionRecord,
} from "../domain/session.js";
import type { OrchestratorManagerResult, PeerStartupInstruction, PeerLaunchAdmission } from "./orchestrator-manager.js";
import type { OrchestratorBindingReader } from "./persistence-ports.js";
import type { SessionLookupPort } from "./session/session-ports.js";

/** Long enough for a real brief, short enough that a transcript cannot be pasted in as one. */
export const PEER_BRIEF_MAX_CHARS = 8_000;

export const AgentCreateOrchestratorParamsSchema = z.object({
  actorSessionId: z.uuid(),
  provider: ProviderIdSchema,
  model: z.string().trim().min(1),
  effort: ReasoningEffortSchema.optional(),
  cwd: z.string().min(1),
  scope: z.enum(["workspace", "fleet"]).default("fleet"),
  projectRoot: ProjectRootSchema.optional(),
  name: z.string().trim().min(1).max(120).optional(),
  brief: z.string().trim().min(1).max(PEER_BRIEF_MAX_CHARS).optional(),
  reason: z.string().trim().min(1).max(500),
  // Blank quotes are readable approval refusals, just like an absent approval.
  approval: z.preprocess((approval) => {
    if (approval !== null && typeof approval === "object" && "quote" in approval
      && typeof approval.quote === "string" && approval.quote.trim().length === 0) return undefined;
    return approval;
  }, PeerApprovalSchema.optional()),
  mutationId: z.string().min(1).max(200).optional(),
});

export type AgentCreateOrchestratorParams = Omit<z.input<typeof AgentCreateOrchestratorParamsSchema>, "approval"> & {
  approval?: z.input<typeof PeerApprovalSchema> | undefined;
};

/**
 * The durable first-instruction receipt's current state. Launch is rendering, not consumption;
 * completion needs the native first turn. `replayed` is reserved for legacy bindings without a
 * receipt, whose original brief status cannot be recovered safely.
 */
export type PeerBriefDelivery =
  | { delivery: "queued" | "rendered" | "submitted" | "acknowledged" | "completed"; instructionId: string; expectedTurn?: number; holdReason?: string }
  | { delivery: "failed"; detail: string }
  | { delivery: "replayed"; detail: string }
  | { delivery: "not-requested" };

/** What the phone can expect, per provider. Cursor orchestrators have no phone-reachable surface. */
export function peerRemoteControlNote(provider: ProviderId): string {
  switch (provider) {
    case "claude":
      return "Launched with Claude Remote Control; it appears in the operator's phone session list once its first turn starts. The broker does not observe the link itself.";
    case "codex":
      return "Launched with Codex remote control through its managed app-server; open it from the Codex app. The broker does not observe the link itself.";
    case "grok":
      return "Grok Build runs on the host. Phone access depends on Remote Control already being enabled and paired. Cyberdeck cannot verify the phone link.";
    case "antigravity":
      return "Launched with Antigravity Remote Control; open it from your phone or another device via the link printed at startup. The broker does not observe the link itself.";
    default:
      return `${provider} orchestrators have no phone-reachable surface; open this peer from Fleet on the machine.`;
  }
}

export type OrchestratorCreateResult =
  | {
    outcome: "CREATED";
    sessionId: string;
    bindingKey: string;
    name?: string;
    provider: string;
    model: string;
    effort?: string;
    scope: OrchestratorScope;
    createdBy: Pick<NonNullable<OrchestratorBinding["createdBy"]>, "sessionId" | "depth" | "approval">;
    grant: CyberdeckCapability[];
    brief: PeerBriefDelivery;
    remoteControl: string;
    warnings: string[];
    retrieval?: "replay";
  }
  | {
    outcome: "DENIED" | "APPROVAL_REQUIRED" | "SELECTION_UNSUPPORTED" | "LAUNCH_FAILED";
    reason: string;
    code?: string;
    retrieval?: "replay";
  };

export interface OrchestratorPeerServiceDeps {
  strigoi?: StrigoiAdmission;
  registry: SessionLookupPort;
  bindings: OrchestratorBindingReader & { list(): Promise<OrchestratorBinding[]> };
  manager: {
    createPeer(input: CreatePeerOrchestratorRequest, startup?: PeerStartupInstruction, admission?: PeerLaunchAdmission): Promise<OrchestratorManagerResult>;
  };
  instructions?: {
    prepareLaunch(input: { actorSessionId: string; target: SessionRecord; message: string; instructionId: string; native?: boolean }): Promise<InstructionRecord>;
    list(targetSessionId?: string): Promise<InstructionRecord[]>;
    flush(targetSessionId: string): Promise<InstructionRecord[]>;
  };
  audit?: { append(event: BrokerEvent): Promise<void> };
  now?: () => number;
}

type ParsedCreate = z.output<typeof AgentCreateOrchestratorParamsSchema>;

/**
 * The one path from an orchestrator's MCP tools to a new orchestrator (MIK-256).
 *
 * Broker policy lives here: who may ask, approval presence, scope and the peer's grant. The prompt
 * requires asking the operator; the broker cannot read that conversation. The manager records what this
 * decided. Refusals are outcomes rather than thrown errors so a caller steering from a phone can
 * read them and act, the same way the stop path answers.
 */
export class OrchestratorPeerService {
  private readonly replays = new Map<string, { result: OrchestratorCreateResult; instructionId?: string }>();
  /**
   * One create at a time per creator. A retry carrying the same `mutationId` while the first is
   * still in flight must wait for its binding or recorded result rather than launch a second peer.
   */
  private readonly inFlight = new Map<string, Promise<unknown>>();
  private readonly now: () => number;

  constructor(private readonly deps: OrchestratorPeerServiceDeps) {
    this.now = deps.now ?? Date.now;
  }

  async create(input: AgentCreateOrchestratorParams): Promise<OrchestratorCreateResult> {
    const request = AgentCreateOrchestratorParamsSchema.parse(input);
    const previous = this.inFlight.get(request.actorSessionId) ?? Promise.resolve();
    const run = previous.catch(() => undefined).then(async () => {
      await admitted(this.deps.strigoi, request.actorSessionId, async () => undefined);
      const replayed = await this.replay(request);
      if (replayed !== undefined) return replayed;
      return this.decide(request);
    });
    this.inFlight.set(request.actorSessionId, run);
    try {
      return await run;
    } finally {
      if (this.inFlight.get(request.actorSessionId) === run) this.inFlight.delete(request.actorSessionId);
    }
  }

  /**
   * A retry's answer, from memory first and the binding log second. The log is what survives a
   * broker restart or an audit write that failed after the peer was already running: the mutation
   * id is persisted on the binding at launch, so the same intent can never launch twice.
   */
  private async replay(request: ParsedCreate): Promise<OrchestratorCreateResult | undefined> {
    if (request.mutationId === undefined) return undefined;
    const cached = this.replays.get(replayKey(request));
    if (cached !== undefined) {
      const recorded = cached.result;
      if (recorded.outcome === "CREATED" && cached.instructionId !== undefined) {
        return { ...recorded, brief: await this.briefState(recorded.sessionId, cached.instructionId), retrieval: "replay" };
      }
      return { ...recorded, retrieval: "replay" };
    }
    const bindings = await this.deps.bindings.list();
    const existing = bindings.find((binding) =>
      binding.createdBy?.sessionId === request.actorSessionId
      && binding.createdBy.mutationId === request.mutationId);
    if (existing === undefined) return undefined;
    const session = this.sessionRecord(existing.sessionId);
    const result: OrchestratorCreateResult = {
      outcome: "CREATED",
      sessionId: existing.sessionId,
      bindingKey: existing.key,
      ...(session?.name === undefined ? {} : { name: session.name }),
      provider: existing.provider,
      model: existing.model ?? request.model,
      ...(existing.effort === undefined ? {} : { effort: existing.effort }),
      scope: existing.scope,
      ...(session?.projectRoot === undefined ? {} : { projectRoot: session.projectRoot }),
      createdBy: {
        sessionId: existing.createdBy!.sessionId,
        ...(existing.createdBy!.depth === undefined ? {} : { depth: existing.createdBy!.depth }),
        ...(existing.createdBy!.approval === undefined ? {} : { approval: existing.createdBy!.approval }),
      },
      grant: [...existing.grant.capabilities],
      brief: existing.initialInstructionId === undefined ? {
        delivery: "replayed",
        detail: "The original create has no durable first-instruction receipt; read the peer thread before sending anything again",
      } : await this.briefState(existing.sessionId, existing.initialInstructionId),
      remoteControl: peerRemoteControlNote(existing.provider),
      warnings: [],
      retrieval: "replay",
    };
    this.record(request, result, existing.initialInstructionId);
    return result;
  }

  private async decide(request: ParsedCreate): Promise<OrchestratorCreateResult> {
    const actor = request.actorSessionId;
    const refusal = await this.admission(request);
    // Admission has not reached the manager. Keep it out of the replay map so the caller can reuse
    // its mutationId after obtaining approval or a changed operator toggle; a missing approval is
    // still journaled, because an unapproved attempt is exactly what the operator wants to see.
    if (refusal !== undefined) {
      if (refusal.outcome === "APPROVAL_REQUIRED") {
        await this.appendAudit("orchestrator.create.result", actor, {
          actorSessionId: actor,
          reason: request.reason,
          outcome: refusal.outcome,
          detail: refusal.reason,
        });
      }
      return refusal;
    }

    let binding = (await this.deps.bindings.findBySessionId(actor))!;
    let capabilities = peerGrantCapabilities(binding.grant.capabilities);
    const depth = (binding.createdBy?.depth ?? 0) + 1;
    const approval = request.approval!;
    if (request.brief !== undefined && this.deps.instructions === undefined) {
      return { outcome: "LAUNCH_FAILED", code: "INSTRUCTION_QUEUE_UNAVAILABLE", reason: "The initial brief cannot be persisted; no peer was launched" };
    }
    const selection = {
      provider: request.provider,
      model: request.model,
      ...(request.effort === undefined ? {} : { effort: request.effort }),
      cwd: request.cwd,
      scope: request.scope,
      ...(request.projectRoot === undefined ? {} : { projectRoot: request.projectRoot }),
    };
    await this.appendAudit("orchestrator.create.requested", actor, {
      actorSessionId: actor,
      reason: request.reason,
      selection,
      ...(request.name === undefined ? {} : { name: request.name }),
      ...(request.mutationId === undefined ? {} : { mutationId: request.mutationId }),
      capabilities,
      approval,
      depth,
      briefRequested: request.brief !== undefined,
    });

    const currentRefusal = await this.admission(request);
    if (currentRefusal !== undefined) return currentRefusal;
    binding = (await this.deps.bindings.findBySessionId(actor))!;
    capabilities = peerGrantCapabilities(binding.grant.capabilities);

    let created: OrchestratorManagerResult;
    let preparedBrief: InstructionRecord | undefined;
    const instructionId = request.brief === undefined ? undefined : randomUUID();
    const nativeBrief = request.provider === "claude"
      || request.provider === "codex"
      || request.provider === "antigravity" || request.provider === "grok";
    const startup: PeerStartupInstruction | undefined = instructionId === undefined ? undefined : {
      id: instructionId,
      message: request.brief!,
      native: nativeBrief,
      prepare: async (target) => {
        preparedBrief = await this.deps.instructions!.prepareLaunch({
          actorSessionId: actor, target, message: request.brief!, instructionId,
          native: nativeBrief,
        });
      },
    };
    try {
      created = await this.deps.manager.createPeer({
        ...selection,
        ...(request.name === undefined ? {} : { name: request.name }),
        createdBy: {
          sessionId: actor,
          approval,
          depth,
          ...(request.mutationId === undefined ? {} : { mutationId: request.mutationId }),
        },
        capabilities,
      }, startup, (apply) => admitted(this.deps.strigoi, actor, async () => {
        if (this.deps.bindings.withAuthority === undefined) throw Object.assign(new Error("Binding authority transaction unavailable"), { code: "AUTHORITY_UNAVAILABLE" });
        return this.deps.bindings.withAuthority(async () => {
          const current = await this.deps.bindings.findBySessionId(actor);
          const refusal = await this.admission(request, { binding: current });
          if (refusal !== undefined) throw Object.assign(new Error(refusal.reason), { code: refusal.code ?? refusal.outcome });
          return apply(peerGrantCapabilities(current!.grant.capabilities));
        });
      }));
    } catch (error) {
      if (preparedBrief !== undefined) await this.deps.instructions!.flush(preparedBrief.targetSessionId).catch(() => undefined);
      const code = error instanceof Error && "code" in error && typeof error.code === "string"
        ? error.code
        : undefined;
      const outcome = code === "ORCHESTRATOR_SELECTION_UNSUPPORTED" || code === "ORCHESTRATOR_PROVIDER_UNSUPPORTED"
        ? "SELECTION_UNSUPPORTED"
        : "LAUNCH_FAILED";
      const reason = error instanceof Error ? error.message : String(error);
      await this.appendAudit("orchestrator.create.result", actor, {
        actorSessionId: actor,
        reason: request.reason,
        outcome,
        detail: reason,
      });
      return this.record(request, { outcome, reason, ...(code === undefined ? {} : { code }) });
    }

    // From here the peer exists. Everything below is reporting, and none of it may turn a
    // running peer into a retry that launches another: record the replay before reading the
    // brief receipt or journaling, and carry reporting failures in the result.
    const warnings = [...(created.warnings ?? [])];
    const result: OrchestratorCreateResult = {
      outcome: "CREATED",
      sessionId: created.session.id,
      bindingKey: created.binding.key,
      ...(created.session.name === undefined ? {} : { name: created.session.name }),
      provider: created.binding.provider,
      model: request.model,
      ...(created.binding.effort === undefined ? {} : { effort: created.binding.effort }),
      scope: created.binding.scope,
      ...(request.projectRoot === undefined ? {} : { projectRoot: request.projectRoot }),
      createdBy: { sessionId: actor, depth, approval },
      grant: [...created.binding.grant.capabilities],
      brief: { delivery: "not-requested" },
      remoteControl: peerRemoteControlNote(created.binding.provider),
      warnings,
    };
    this.record(request, result, instructionId);
    if (startup?.native === false) {
      const flush = () => this.deps.instructions!.flush(created.session.id).catch((error) => {
        warnings.push(`Initial queue flush failed: ${error instanceof Error ? error.message : String(error)}`);
      });
      if (!this.deps.strigoi?.deferDelivery(flush)) await flush();
    }
    result.brief = instructionId === undefined ? { delivery: "not-requested" }
      : await this.briefState(created.session.id, instructionId);
    try {
      await this.appendAudit("orchestrator.create.result", created.session.id, {
        actorSessionId: actor,
        targetSessionId: created.session.id,
        bindingKey: created.binding.key,
        reason: request.reason,
        outcome: "CREATED",
        brief: result.brief.delivery,
      });
    } catch (error) {
      warnings.push(`The create result could not be journaled: ${error instanceof Error ? error.message : String(error)}`);
    }
    return result;
  }

  /** Every refusal that needs no launch, in the order a caller would want to hear about them. */
  private async admission(request: ParsedCreate, snapshot?: { binding: OrchestratorBinding | undefined }): Promise<Exclude<OrchestratorCreateResult, { outcome: "CREATED" }> | undefined> {
    const actor = request.actorSessionId;
    const binding = snapshot === undefined ? await this.deps.bindings.findBySessionId(actor) : snapshot.binding;
    if (binding === undefined) {
      return { outcome: "DENIED", code: "ACTOR_NOT_AUTHORIZED", reason: `${actor} is not a bound Cyberdeck orchestrator` };
    }
    const inactive = () => {
      const record = this.sessionRecord(actor);
      return record?.kind === "orchestrator" && record.executionState === "active" && record.exitCode === null
        ? undefined : { outcome: "DENIED" as const, code: "ACTOR_NOT_ACTIVE", reason: `${actor} is not an active Cyberdeck orchestrator` };
    };
    const activityRefusal = inactive();
    if (activityRefusal !== undefined) return activityRefusal;
    if (request.approval === undefined) {
      return {
        outcome: "APPROVAL_REQUIRED",
        reason: "ask the operator in your current conversation and pass their express approval verbatim as approval.quote",
      };
    }
    // `grantAllows` already narrows a workspace creator to its own cwd; the one case it cannot see
    // is a workspace creator asking for a fleet peer, whose cwd matches but whose reach does not.
    if (!grantAllows(binding.grant, "orchestrator.create", { cwd: request.cwd })) {
      return {
        outcome: "DENIED",
        code: "CAPABILITY_DENIED",
        reason: "orchestrator.create is outside this orchestrator's grant; the operator can run `cyberdeck orchestrator peer-create on`",
      };
    }
    // The operator toggle writes only the scope's primary. Read it fresh for every admission:
    // peers and descendants retain their own grants, but must obey that durable scope hard stop.
    const primary = await this.deps.bindings.get(orchestratorKey(binding.scope));
    if (primary !== undefined && !primary.grant.capabilities.includes("orchestrator.create")) {
      return {
        outcome: "DENIED",
        code: "SCOPE_PEER_CREATE_OFF",
        reason: "Peer creation is disabled for this scope by `cyberdeck orchestrator peer-create off`; the operator can run `cyberdeck orchestrator peer-create on`",
      };
    }
    if (binding.scope.kind === "workspace" && request.scope === "fleet") {
      return {
        outcome: "DENIED",
        code: "SCOPE_WIDENS",
        reason: `A workspace orchestrator may only create peers in its own workspace ${binding.scope.cwd}, not fleet-wide`,
      };
    }
    return inactive();
  }

  private record<T extends OrchestratorCreateResult>(request: ParsedCreate, result: T, instructionId?: string): T {
    if (request.mutationId !== undefined) this.replays.set(replayKey(request), { result, ...(instructionId === undefined ? {} : { instructionId }) });
    return result;
  }

  private async briefState(
    targetSessionId: string,
    instructionId: string,
  ): Promise<PeerBriefDelivery> {
    try {
      const record = (await this.deps.instructions?.list(targetSessionId))?.find(({ id }) => id === instructionId);
      if (record === undefined) return { delivery: "failed", detail: `Initial instruction receipt ${instructionId} is missing; inspect the peer before retrying` };
      if (record.status === "undelivered" || record.status === "cancelled") {
        return {
          delivery: "failed",
          detail: `The brief was ${record.status}: the peer reached a terminal state before consuming it`,
        };
      }
      return {
        delivery: record.status === "accepted" ? "queued" : record.status,
        instructionId: record.id,
        ...(record.expectedTurn === undefined ? {} : { expectedTurn: record.expectedTurn }),
        ...(record.holdReason === undefined ? {} : { holdReason: record.holdReason }),
      };
    } catch (error) {
      return {
        delivery: "failed",
        detail: `${error instanceof Error ? error.message : String(error)}; inspect the peer and receipt ${instructionId} before retrying`,
      };
    }
  }

  private sessionRecord(sessionId: string): SessionRecord | undefined {
    try {
      return this.deps.registry.get(sessionId);
    } catch {
      return undefined;
    }
  }

  private async appendAudit(
    type: Extract<BrokerEventType, "orchestrator.create.requested" | "orchestrator.create.result">,
    sessionId: string,
    data: Record<string, unknown>,
  ): Promise<void> {
    await this.deps.audit?.append({
      id: randomUUID(),
      type,
      sessionId,
      occurredAt: new Date(this.now()).toISOString(),
      data,
    });
  }
}

function replayKey(request: ParsedCreate): string {
  return `${request.actorSessionId}:${request.mutationId}`;
}
