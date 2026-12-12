import { createHash } from "node:crypto";
import { z } from "zod";
import {
  CapabilityGrantSchema,
  CyberdeckCapabilitySchema,
  type CyberdeckCapability,
} from "./capability.js";
import {
  ApprovalModeSchema,
  ProjectRootSchema,
  ProviderIdSchema,
  ReasoningEffortSchema,
  SandboxSchema,
} from "./session.js";
import type { ControllerIdentity } from "./worker-coordination.js";

export const OrchestratorScopeSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("workspace"), cwd: z.string().min(1) }),
  z.object({ kind: z.literal("fleet") }),
]);

/**
 * What a binding *is*, in one word, on the record itself.
 *
 * `primary` is the one binding a scope answers with: exactly one per `fleet` or
 * `workspace:<cwd>` key, replaced by rebinding. `peer` is an additional orchestrator bound to that
 * same scope alongside it — `cyberdeck_orchestrator_create` makes one without replacing the
 * primary, whose grant also carries the scope's peer-create kill-switch.
 */
export const OrchestratorBindingKindSchema = z.enum(["primary", "peer", "resident"]);

/** Model-asserted operator approval; validate presence without rewriting the verbatim quote. */
export const PeerApprovalSchema = z.object({
  kind: z.enum(["per-create", "standing"]),
  quote: z.string().min(1).max(500).refine((quote) => quote.trim().length > 0, "Approval quote must not be blank"),
  channel: z.enum(["remote-control", "terminal", "fleet", "other"]),
  grantedAt: z.iso.datetime({ offset: true }).optional(),
});

/** The marker a peer key carries between its scope's key and the peer session's own id. */
const PEER_KEY_MARKER = ":peer:";
export const STRIGOI_KEY = "resident:strigoi";
const CONTROLLER_ID_PREFIX = "orchestrator:";
const MAX_CONTROLLER_ID_LENGTH = 256;
const HASH_SUFFIX_PREFIX = ":sha256:";
const SHA256_HEX_LENGTH = 64;

const OrchestratorBindingRecordSchema = z.object({
  key: z.string().min(1),
  /**
   * Absent in every binding written before MIK-98. Those records are still on disk in an
   * append-only log, so the field is optional on read and filled in from a peer key's structural
   * session-id suffix, which is how peer-ness was recorded before it had a name. New records write
   * it explicitly, and that persisted value is authoritative.
   */
  kind: OrchestratorBindingKindSchema.optional(),
  sessionId: z.uuid(),
  provider: ProviderIdSchema,
  model: z.string().optional(),
  effort: ReasoningEffortSchema.optional(),
  cwd: z.string().min(1),
  sandbox: SandboxSchema,
  scope: OrchestratorScopeSchema,
  grant: CapabilityGrantSchema,
  resident: z.object({ name: z.literal("strigoi"), incarnation: z.number().int().positive() }).optional(),
  /**
   * The orchestrator that asked for this peer through `cyberdeck_orchestrator_create`. Absent on
   * every primary and on peers Fleet created by hand; present only on peers an orchestrator made.
   */
  createdBy: z.object({
    sessionId: z.uuid(),
    /** The creator's idempotency key, so a retry after a restart finds this peer instead of launching another. */
    mutationId: z.string().min(1).max(200).optional(),
    approval: PeerApprovalSchema.optional(),
    depth: z.number().int().nonnegative().optional(),
  }).optional(),
  /** Durable first-instruction receipt, present only when a create included a brief. */
  initialInstructionId: z.uuid().optional(),
  /** Legacy field retained only so pre-box-preference binding records remain readable. */
  workerPreferences: z.object({
    caveman: z.boolean().optional(),
  }).optional(),
  createdAt: z.iso.datetime(),
  updatedAt: z.iso.datetime(),
});

export const OrchestratorBindingSchema = OrchestratorBindingRecordSchema
  .transform((record) => ({
    ...record,
    kind: record.kind ?? bindingKindFromKey(record.key, record.sessionId),
  }))
  .refine(
    (binding) => binding.kind !== "peer"
      || peerPrimaryKey(binding.key, binding.sessionId) !== undefined,
    "A peer binding's key must end with its :peer:<sessionId> suffix",
  )
  .refine((binding) => binding.kind !== "resident" || (
    binding.key === STRIGOI_KEY && binding.scope.kind === "fleet"
    && binding.resident !== undefined && binding.grant.subjectSessionId === binding.sessionId
    && binding.grant.scope.kind === "fleet"
  ), "A resident binding must identify Strigoi and its fleet grant")
  .refine((binding) => binding.kind === "resident" || binding.resident === undefined,
    "Resident metadata belongs only to resident bindings")
  .refine((binding) => binding.key !== STRIGOI_KEY || binding.kind === "resident",
    "The Strigoi key is reserved for the resident binding");

/**
 * Every capability a binding is granted, primary or peer.
 *
 * There is one list because there is one authority. A binding that may `thread.enqueue` to a worker
 * is a binding the lease substrate must accept as that worker's controller, so a peer either holds
 * this whole list and a durable controller identity, or neither. That invariant is what MIK-98
 * closed: `orchestratorController` below is total, so no binding can be handed a capability the
 * lease substrate would then refuse to honor for it.
 */
export const ORCHESTRATOR_GRANT_CAPABILITIES: readonly CyberdeckCapability[] = [
  "thread.list",
  "thread.read",
  "thread.enqueue",
  "worker.start",
  "orchestrator.inspect",
  "orchestrator.stop",
  "orchestrator.create",
  "workflow.run",
];

/**
 * The grant a peer created by an orchestrator receives: its creator's capabilities unchanged.
 * This is the only place that list is derived, including any future narrowing, so the
 * controller identity `orchestratorController` proves for it stays the same total function every
 * other binding goes through; nothing here can hand a peer a capability the lease substrate would
 * refuse (see the MIK-98 invariant in CLAUDE.md).
 */
export function peerGrantCapabilities(
  creator: readonly CyberdeckCapability[],
): CyberdeckCapability[] {
  return [...creator];
}

export const EnsureOrchestratorRequestSchema = z.object({
  projectRoot: ProjectRootSchema.optional(),
  provider: ProviderIdSchema.optional(),
  model: z.string().optional(),
  effort: ReasoningEffortSchema.optional(),
  approvalMode: ApprovalModeSchema.optional(),
  cwd: z.string().min(1),
  scope: z.enum(["workspace", "fleet"]).default("fleet"),
});

export const CreateOrchestratorRequestSchema = EnsureOrchestratorRequestSchema.extend({
  projectRoot: ProjectRootSchema.optional(),
  provider: ProviderIdSchema,
  model: z.string().trim().min(1),
});

export const ResetOrchestratorRequestSchema = EnsureOrchestratorRequestSchema.pick({
  cwd: true,
  scope: true,
}).extend({ sessionId: z.uuid().optional() });

/**
 * One operator toggle of one durable delegation grant on one scope's binding. `enabled` absent
 * reads the current state without writing.
 */
export const OrchestratorGrantToggleRequestSchema = ResetOrchestratorRequestSchema.extend({
  enabled: z.boolean().optional(),
});

export const FableWorkersRequestSchema = OrchestratorGrantToggleRequestSchema;
export const PeerCreateRequestSchema = OrchestratorGrantToggleRequestSchema;

/** A peer an orchestrator asked for: `create`'s selection plus who asked and what it may hold. */
export const CreatePeerOrchestratorRequestSchema = CreateOrchestratorRequestSchema.extend({
  name: z.string().trim().min(1).max(120).optional(),
  createdBy: z.object({
    sessionId: z.uuid(),
    mutationId: z.string().min(1).max(200).optional(),
    approval: PeerApprovalSchema.optional(),
    depth: z.number().int().nonnegative().optional(),
  }),
  capabilities: z.array(CyberdeckCapabilitySchema),
});

export const CavemanWorkersRequestSchema = z.object({
  enabled: z.boolean().optional(),
});

export const OrchestratorBindingResetSchema = z.object({
  recordType: z.literal("reset"),
  key: z.string().min(1),
  resetAt: z.iso.datetime(),
});

export type OrchestratorScope = z.infer<typeof OrchestratorScopeSchema>;
export type OrchestratorBindingKind = z.infer<typeof OrchestratorBindingKindSchema>;
export type PeerApproval = z.infer<typeof PeerApprovalSchema>;
export type OrchestratorBinding = z.infer<typeof OrchestratorBindingSchema>;
export type EnsureOrchestratorRequest = z.infer<typeof EnsureOrchestratorRequestSchema>;
export type CreateOrchestratorRequest = z.infer<typeof CreateOrchestratorRequestSchema>;
export type ResetOrchestratorRequest = z.infer<typeof ResetOrchestratorRequestSchema>;
export type OrchestratorGrantToggleRequest = z.infer<typeof OrchestratorGrantToggleRequestSchema>;
export type FableWorkersRequest = z.infer<typeof FableWorkersRequestSchema>;
export type PeerCreateRequest = z.infer<typeof PeerCreateRequestSchema>;
export type CreatePeerOrchestratorRequest = z.infer<typeof CreatePeerOrchestratorRequestSchema>;
export type CavemanWorkersRequest = z.infer<typeof CavemanWorkersRequestSchema>;
export type OrchestratorBindingReset = z.infer<typeof OrchestratorBindingResetSchema>;

export interface OrchestratorGrantToggleResult {
  key: string;
  configured: boolean;
  enabled: boolean;
  sessionId?: string;
}

export type FableWorkersResult = OrchestratorGrantToggleResult;
export type PeerCreateResult = OrchestratorGrantToggleResult;

export interface CavemanWorkersResult {
  scope: "box";
  enabled: boolean;
}

/** Inspect exposes the durable lineage in full, including legacy records with missing fields. */
export function orchestratorInspectionBinding(binding: OrchestratorBinding | undefined): {
  bound: boolean;
  key?: string;
  createdBy?: OrchestratorBinding["createdBy"];
  /** Worker-control leases arrive separately; null must not be inferred as stale. */
  controlLease: null;
} {
  return {
    bound: binding !== undefined,
    ...(binding === undefined ? {} : { key: binding.key }),
    ...(binding?.createdBy === undefined ? {} : { createdBy: binding.createdBy }),
    controlLease: null,
  };
}

export function orchestratorKey(scope: OrchestratorScope): string {
  return scope.kind === "fleet" ? "fleet" : `workspace:${scope.cwd}`;
}

/** The durable controller id a binding proves, primary or peer. One key, one controller. */
export function orchestratorControllerId(key: string): string {
  return `${CONTROLLER_ID_PREFIX}${boundedControllerKey(key)}`;
}

/** The key of a peer bound alongside `primaryKey`, named by the peer session it belongs to. */
export function peerOrchestratorKey(primaryKey: string, sessionId: string): string {
  return `${primaryKey}${PEER_KEY_MARKER}${sessionId}`;
}

/** The scope key a binding belongs to: its own for a primary, its primary's for a peer. */
export function primaryOrchestratorKey(key: string): string {
  return peerPrimaryKey(key) ?? key;
}

function bindingKindFromKey(key: string, sessionId: string): OrchestratorBindingKind {
  return peerPrimaryKey(key, sessionId) === undefined ? "primary" : "peer";
}

/** Parse only the suffix emitted by `peerOrchestratorKey`, never marker text inside a cwd. */
function peerPrimaryKey(key: string, expectedSessionId?: string): string | undefined {
  const marker = key.lastIndexOf(PEER_KEY_MARKER);
  if (marker === -1) return undefined;
  const sessionId = key.slice(marker + PEER_KEY_MARKER.length);
  if (expectedSessionId === undefined) {
    if (!z.uuid().safeParse(sessionId).success) return undefined;
  } else if (sessionId !== expectedSessionId) {
    return undefined;
  }
  return key.slice(0, marker);
}

/**
 * The one derivation of a binding's durable controller identity. Every caller — the orchestrator
 * control plane, the worker reporting channel, the legacy migration, and Fleet's ownership lens —
 * reads it from here, because three private copies of this rule is exactly how a peer came to be
 * allowed to enqueue to a worker it was then refused control and observation of (MIK-98).
 *
 * A peer is a controller in its own right: a distinct `controllerId`, so two peers of one scope can
 * never take each other's leases, inside the scope's `familyId`, so a peer's workers belong to the
 * same orchestrator family as the primary's rather than to a conversation that ends. Nothing here
 * is derived from a session: the peer's key is durable in the binding log, and the identity it
 * proves survives a broker restart exactly as a primary's does.
 */
export function orchestratorController(binding: OrchestratorBinding): ControllerIdentity {
  const primaryKey = binding.kind === "peer" ? primaryOrchestratorKey(binding.key) : binding.key;
  const scopeId = boundedControllerKey(binding.key);
  return {
    controllerId: orchestratorControllerId(binding.key),
    familyId: orchestratorControllerId(primaryKey),
    scope: binding.scope.kind === "fleet"
      ? { kind: "fleet", scopeId }
      : { kind: "worktree", scopeId, worktreePath: binding.scope.cwd },
  };
}

/** Preserve every existing short identity; hash only keys that would exceed controller cap. */
function boundedControllerKey(key: string): string {
  const maxKeyLength = MAX_CONTROLLER_ID_LENGTH - CONTROLLER_ID_PREFIX.length;
  if (key.length <= maxKeyLength) return key;
  const digest = createHash("sha256").update(key).digest("hex");
  const readableLength = maxKeyLength - HASH_SUFFIX_PREFIX.length - SHA256_HEX_LENGTH;
  return `${key.slice(0, readableLength)}${HASH_SUFFIX_PREFIX}${digest}`;
}
