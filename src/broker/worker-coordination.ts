import { adoptionReceipt, type AdoptBatchInput, type AdoptBatchResult } from "./worker-adoption.js";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { z } from "zod";
import {
  CheckpointRequestSchema, ControllerIdentitySchema, ControllerLivenessSchema, EventAckSchema,
  OwnershipMutationResultSchema, OwnershipSelectorSchema, OwnershipSubjectSchema,
  TERMINAL_WORKER_LIFECYCLES, WORKER_COORDINATION_SCHEMA_VERSION, WORKER_EVENT_LIMITS, WorkerEventSchema,
  type CheckpointRequest, type ControllerIdentity, type ControllerLiveness, type EventAck,
  type MutationReceipt, type OwnershipAuditRecord, type OwnershipMutationResult,
  type OwnershipOperationSchema, type OwnershipOutcome, type OwnershipSelector,
  type OwnershipSubject, type StoredWorkerEvent, type WorkerEvent, type WorkerLifecycle,
} from "../domain/worker-coordination.js";
import {
  WorkerBudgetAllocationSchema, WorkerBudgetAdjustmentDirectionSchema, WorkerBudgetDeclarationSchema,
  WorkerBudgetMeasurementSchema, WorkerBudgetMutationResultSchema, WorkerBudgetRecordSchema,
  WorkerProviderRemainingSchema, createWorkerBudgetRecord, monotonicBudgetMeasurement,
  monotonicProviderRemaining, wallClockBudgetAt, workerBudgetEnforcementTransitionAllowed, workerBudgetThresholdEnforcement,
  type WorkerBudgetAdjustmentDirection, type WorkerBudgetDeclaration, type WorkerBudgetEnforcement,
  type WorkerBudgetMeasurement, type WorkerBudgetMutationResult, type WorkerBudgetRecord, type WorkerProviderRemaining,
} from "../domain/worker-budget.js";
import { WorkerHandoffSchema, type HandoffManifestEntry, type WorkerHandoff } from "../domain/worker-handoff.js";
import type { CoordinationTransaction } from "../domain/worker-coordination-state.js";
import type { WorkerCoordinationRepository } from "./worker-coordination-ports.js";
import { controllerLiveness, heartbeatObservation, isControlled, leaseHasExpired, observedLeaseCopy,
  storedLeaseMatches, type CurrentLeaseObservation } from "./worker-lease-liveness.js";

type OwnershipOperation = z.infer<typeof OwnershipOperationSchema>;

export class WorkerCoordinationError extends Error {
  constructor(
    readonly code:
      | "SUBJECT_NOT_FOUND"
      | "MUTATION_ID_COLLISION"
      | "IMMUTABLE_ORIGIN_MISMATCH"
      | "LEASE_TOKEN_INVALID"
      | "OWNERSHIP_LOST"
      | "LEASE_EXPIRED"
      | "CHECKPOINT_NOT_FOUND"
      | "CHECKPOINT_IDENTITY_COLLISION"
      | "EVENT_NOT_FOUND"
      | "HANDOFF_NOT_FOUND"
      | "BUDGET_ALREADY_DECLARED"
      | "BUDGET_NOT_DECLARED"
      | "BUDGET_UNSUPPORTED_SUBJECT"
      | "BUDGET_REVISION_CONFLICT"
      | "BUDGET_UNIT_MISMATCH"
      | "BUDGET_ADJUSTMENT_INVALID"
      | "BUDGET_ENFORCEMENT_INVALID"
      | "INVALID_EVENT",
    message: string,
  ) {
    super(message);
    this.name = "WorkerCoordinationError";
  }
}

export interface WorkerCoordinationOptions {
  store: WorkerCoordinationRepository;
  now?: () => string;
  idFactory?: () => string;
  tokenFactory?: () => string;
  leaseDurationMs?: number;
  gracePeriodMs?: number;
  eventRateLimit?: number;
  eventRateWindowMs?: number;
  maxQueuedEventsPerWorker?: number;
  maxProjectionPageSize?: number;
}

export interface RegisterSubjectInput {
  mutationId: string;
  actor: ControllerIdentity;
  subjectId: string;
  subjectKind?: "worker" | "orchestrator";
  origin: OwnershipSubject["origin"];
  lifecycle: WorkerLifecycle;
  resources: OwnershipSubject["resources"];
  controller?: ControllerIdentity;
  budget?: WorkerBudgetDeclaration;
  reason: string;
}

interface BudgetMutationInput {
  mutationId: string;
  subjectId: string;
  reason: string;
}

export interface DeclareBudgetInput extends BudgetMutationInput {
  declaration: WorkerBudgetDeclaration;
}

export interface ObserveBudgetInput extends BudgetMutationInput {
  measurement: WorkerBudgetMeasurement;
  providerRemaining?: WorkerProviderRemaining;
}

export interface AdjustBudgetInput extends BudgetMutationInput {
  expectedRevision: number;
  direction: WorkerBudgetAdjustmentDirection;
  amount: number;
}

export interface AdvanceBudgetEnforcementInput extends BudgetMutationInput {
  expectedRevision: number;
  state: "soft-notified" | "hard-stop-requested";
}

export type WorkerBudgetUpdateListener = (
  subjectId: string,
  budget: WorkerBudgetRecord,
) => void;

interface LeaseMutationInput {
  mutationId: string;
  actor: ControllerIdentity;
  selector: OwnershipSelector;
  reason: string;
}

export interface AcquireInput extends LeaseMutationInput {
  controller: ControllerIdentity;
}

export interface AuthenticatedLeaseInput extends LeaseMutationInput {
  controller: ControllerIdentity;
  /** Single-scope convenience. Group scopes use one broker-issued token per subject. */
  leaseToken?: string;
  leaseTokens?: Readonly<Record<string, string>>;
  leaseVersion?: number;
}

export interface TransferInput extends AuthenticatedLeaseInput {
  newController: ControllerIdentity;
}

export interface AdoptInput extends LeaseMutationInput {
  newController: ControllerIdentity;
}

export type { AdoptBatchInput, AdoptBatchResult } from "./worker-adoption.js";

/**
 * One worker in a directed handoff.
 *
 * `register` is present exactly when the broker has never held a lease subject for this worker —
 * the operator started it by hand. Registering it in a separate call first would leave an orphaned
 * subject behind whenever the batch then aborts, which the fleet list renders as a claimable
 * worker that nothing claimed. Carrying the spec here is what keeps that registration inside the
 * same all-or-nothing transaction as the transfer it exists for.
 */
export interface HandoffBatchMember {
  subjectId: string;
  /** The recipient-facing thread name, when the caller knows one. */
  name?: string;
  register?: {
    origin: OwnershipSubject["origin"];
    lifecycle: WorkerLifecycle;
    resources: OwnershipSubject["resources"];
  };
}

export interface HandoffBatchInput {
  mutationId: string;
  actor: ControllerIdentity;
  recipient: ControllerIdentity;
  recipientSessionId: string;
  directive: string;
  members: readonly HandoffBatchMember[];
  reason: string;
  handoffId?: string;
  /**
   * What the broker's process bookkeeping says a member's lifecycle is, asked inside the
   * transaction that commits the transfer.
   *
   * A subject's own lifecycle is only as fresh as the last thing that reconciled it, so a caller
   * that checked the registry before building this batch can be overtaken by a worker exiting
   * while the batch is assembled. This is the seam that lets the substrate ask again at the last
   * moment it can still refuse. It may only escalate: a terminal answer aborts the batch, and a
   * live one never overrides a subject the substrate already holds as terminal. It is not part of
   * the request payload and never keys a mutation.
   */
  observeLifecycle?: (subjectId: string) => WorkerLifecycle | undefined;
}

export interface HandoffBatchResult extends OwnershipMutationResult {
  committed: boolean;
  /** Written only on a committed batch, in the same transaction as the leases it announces. */
  handoff?: WorkerHandoff;
}

export interface EventSubmissionInput {
  mutationId: string;
  controller: ControllerIdentity;
  leaseToken: string;
  event: unknown;
}

export interface EventResolutionInput {
  mutationId: string;
  controller: ControllerIdentity;
  leaseToken: string;
  eventId: string;
  resolution: "acknowledged" | "answered" | "superseded" | "closed";
  reason: string;
}

export interface EventProjectionFilter {
  workerIds?: string[];
  taskId?: string;
  waveId?: string;
  severities?: WorkerEvent["severity"][];
  kinds?: WorkerEvent["kind"][];
  intervention?: "unresolved" | "resolved" | "any";
}

export interface EventProjection {
  events: StoredWorkerEvent[];
  nextCursor: number;
  hasMore: boolean;
}

export interface WorkerEventSummary {
  unresolvedCount: number;
  lastOrdinal: number;
}

export interface CheckpointRequestInput {
  mutationId: string;
  controller: ControllerIdentity;
  leaseToken: string;
  correlationId: string;
  workerId: string;
  focus?: string;
  question?: string;
  mode?: "non-blocking" | "decision-gate";
}

const BROKER_ACTOR: ControllerIdentity = {
  controllerId: "cyberdeck-broker",
  familyId: "cyberdeck-broker",
  scope: { kind: "fleet", scopeId: "local-broker" },
};

/**
 * Durable broker-side state machine for controller leases and bounded worker event streams.
 * No provider, transcript, MCP, CLI, or UI assumptions live here.
 */
export class WorkerCoordinationService {
  private readonly subjects = new Map<string, OwnershipSubject>();
  private readonly subjectsBySession = new Map<string, Set<string>>();
  private evidenceUncertain = false;
  private publishing: { subjects: readonly OwnershipSubject[]; settled: Promise<void> } | undefined;
  private readonly events = new Map<string, StoredWorkerEvent>();
  private readonly checkpoints = new Map<string, CheckpointRequest>();
  private readonly eventSummaries = new Map<string, WorkerEventSummary>();
  private readonly audits: OwnershipAuditRecord[] = [];
  private readonly liveness = new Map<string, ControllerLiveness>();
  private readonly handoffs = new Map<string, WorkerHandoff>();
  private readonly receipts = new Map<string, MutationReceipt>();
  private readonly budgetListeners = new Set<WorkerBudgetUpdateListener>();
  private initialized = false;
  private tail = Promise.resolve();
  private nextOrdinal = 1;
  private readonly leaseDurationMs: number;
  private readonly gracePeriodMs: number;
  private readonly eventRateLimit: number;
  private readonly eventRateWindowMs: number;
  private readonly maxQueuedEventsPerWorker: number;
  private readonly maxProjectionPageSize: number;

  constructor(private readonly options: WorkerCoordinationOptions) {
    this.leaseDurationMs = options.leaseDurationMs ?? 30_000;
    this.gracePeriodMs = options.gracePeriodMs ?? 15_000;
    this.eventRateLimit = options.eventRateLimit ?? 20;
    this.eventRateWindowMs = options.eventRateWindowMs ?? 60_000;
    this.maxQueuedEventsPerWorker = options.maxQueuedEventsPerWorker ?? 256;
    this.maxProjectionPageSize = options.maxProjectionPageSize ?? 100;
  }

  async initialize(): Promise<void> {
    if (this.initialized) return;
    const state = await this.options.store.load();
    for (const subject of state.subjects) this.recordSubject(subject);
    for (const event of state.events) {
      this.recordEvent(event);
      this.nextOrdinal = Math.max(this.nextOrdinal, event.ordinal + 1);
    }
    for (const checkpoint of state.checkpoints) {
      this.checkpoints.set(checkpointKey(checkpoint.workerId, checkpoint.correlationId), checkpoint);
    }
    for (const audit of state.audits) this.audits.push(audit);
    for (const entry of state.liveness) this.liveness.set(entry.controller.controllerId, entry);
    for (const handoff of state.handoffs) this.handoffs.set(handoff.handoffId, handoff);
    for (const receipt of state.receipts) this.receipts.set(receipt.mutationId, receipt);
    this.initialized = true;
  }

  getSubject(subjectId: string): OwnershipSubject | undefined {
    const subject = this.subjects.get(subjectId);
    return subject === undefined ? undefined : this.expiredCopy(subject, this.now());
  }

  /** Includes expired leases. An ambiguous write requires durable lookup until service recovery. */
  async hasEvidenceOwnership(sessionIds: readonly string[], controllerId: string): Promise<boolean | undefined> {
    this.assertReady();
    // Wait only for affected publications. The service queue would deadlock withInstructionAuthority.
    const pending = this.publishing;
    if (pending?.subjects.some(s => sessionIds.includes(s.resources.sessionId ?? "")
      || sessionIds.includes(this.subjects.get(s.subjectId)?.resources.sessionId ?? ""))) await pending.settled;
    if (this.evidenceUncertain) return undefined;
    for (const id of sessionIds) {
      for (const subjectId of this.subjectsBySession.get(id) ?? []) {
        const subject = this.requireSubject(subjectId);
        if (subject.origin.creatorControllerId === controllerId || subject.lease.controller?.controllerId === controllerId) return true;
      }
    }
    return false;
  }

  listSubjects(): OwnershipSubject[] {
    const now = this.now();
    return [...this.subjects.values()].map((subject) => this.expiredCopy(subject, now));
  }

  listControllerLiveness(): ControllerLiveness[] {
    return [...this.liveness.values()];
  }

  hasCurrentLease(input: CurrentLeaseObservation): boolean {
    const subject = this.subjects.get(input.sessionId);
    return storedLeaseMatches(subject, input, this.now()) && !this.isExpired(subject!, this.now());
  }

  /** Internal final instruction effect; serialized with transfer/release/cancellation authority. */
  withInstructionAuthority<T>(subjectId: string, controller: ControllerIdentity, token: string, version: number, apply: () => T | Promise<T>): Promise<T> {
    return this.exclusive(async () => {
      this.assertReady();
      const subject = this.requireSubject(subjectId);
      const code = this.authCode(subject, controller, token, version, this.now());
      if (code) throw Object.assign(new Error(code), { code: "OWNERSHIP_LOST" });
      return apply();
    });
  }

  getBudget(subjectId: string): WorkerBudgetRecord | undefined {
    return this.subjects.get(subjectId)?.budget;
  }

  onBudgetUpdate(listener: WorkerBudgetUpdateListener): () => void {
    this.budgetListeners.add(listener);
    return () => this.budgetListeners.delete(listener);
  }

  async declareBudget(input: DeclareBudgetInput): Promise<WorkerBudgetMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const declaration = WorkerBudgetDeclarationSchema.parse(input.declaration);
      const requestHash = hashBudgetRequest({
        subjectId: input.subjectId,
        declaration,
        reason: input.reason,
      });
      const replay = this.replayBudget(input.mutationId, "budget-declare", requestHash);
      if (replay !== undefined) return replay;
      const subject = this.requireBudgetableSubject(input.subjectId);
      const current = subject.budget;
      if (
        current !== undefined
        && canonicalJson(current.declaration) !== canonicalJson(declaration)
      ) {
        throw new WorkerCoordinationError(
          "BUDGET_ALREADY_DECLARED",
          `Subject ${input.subjectId} already has a different budget declaration`,
        );
      }
      if (current !== undefined) {
        const result = this.budgetResult(
          input.mutationId,
          "budget-declare",
          input.subjectId,
          current,
          false,
        );
        await this.persistBudgetReceipt(result, requestHash, {
          audits: [this.budgetAudit(
            input,
            "budget-declare",
            subject,
            "ALREADY_DECLARED",
          )],
        });
        return result;
      }

      const now = this.now();
      const budget = createWorkerBudgetRecord(declaration, now);
      const updated = OwnershipSubjectSchema.parse({
        ...subject,
        budget,
        updatedAt: now,
      });
      const result = this.budgetResult(
        input.mutationId,
        "budget-declare",
        input.subjectId,
        budget,
        true,
      );
      await this.persistBudgetReceipt(result, requestHash, {
        subjects: [updated],
        audits: [this.budgetAudit(input, "budget-declare", updated, "DECLARED")],
      });
      this.notifyBudgetUpdate(input.subjectId, budget);
      return result;
    });
  }

  /** A delayed timer must evaluate the current revision inside the same lock as adjustments.
   * Only a threshold transition earns a durable receipt, before any external side effect. */
  async checkWallClockDeadline(subjectId: string): Promise<WorkerBudgetRecord> {
    return this.exclusive(async () => {
      this.assertReady();
      const subject = this.requireBudgetableSubject(subjectId);
      const current = this.requireBudget(subject);
      if (current.declaration.allocation.unit !== "wall-clock-ms") {
        throw new WorkerCoordinationError("BUDGET_UNIT_MISMATCH", "Only wall-clock budgets have deadlines");
      }
      const now = this.now();
      const snapshot = wallClockBudgetAt(current, subject.origin.createdAt, now);
      const enforcement = observedBudgetEnforcement(snapshot, now);
      if (enforcement.state === current.enforcement.state) return current;

      const mutationId = `worker-budget:deadline:${subjectId}:r${current.revision}:${enforcement.state}`;
      const input = { mutationId, reason: "worker wall-clock deadline" };
      const requestHash = hashBudgetRequest(input);
      if (this.replayBudget(mutationId, "budget-enforce", requestHash)) return current;
      const budget = WorkerBudgetRecordSchema.parse({ ...snapshot, enforcement, updatedAt: now });
      const updated = OwnershipSubjectSchema.parse({ ...subject, budget, updatedAt: now });
      const result = this.budgetResult(mutationId, "budget-enforce", subjectId, budget, true);
      await this.persistBudgetReceipt(result, requestHash, {
        subjects: [updated],
        audits: [this.budgetAudit(input, "budget-enforce", updated, enforcement.state.toUpperCase())],
      });
      this.notifyBudgetUpdate(subjectId, budget);
      return budget;
    });
  }

  async observeBudget(input: ObserveBudgetInput): Promise<WorkerBudgetMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const measurement = WorkerBudgetMeasurementSchema.parse(input.measurement);
      const providerRemaining = input.providerRemaining === undefined
        ? undefined
        : WorkerProviderRemainingSchema.parse(input.providerRemaining);
      const requestHash = hashBudgetRequest({
        subjectId: input.subjectId,
        measurement,
        providerRemaining: providerRemaining ?? null,
        reason: input.reason,
      });
      const replay = this.replayBudget(input.mutationId, "budget-observe", requestHash);
      if (replay !== undefined) return replay;
      const subject = this.requireBudgetableSubject(input.subjectId);
      const current = this.requireBudget(subject);
      if (
        measurement.status === "known"
        && measurement.unit !== current.declaration.allocation.unit
      ) {
        throw new WorkerCoordinationError(
          "BUDGET_UNIT_MISMATCH",
          `Budget uses ${current.declaration.allocation.unit}; observation uses ${measurement.unit}`,
        );
      }

      if (current.declaration.allocation.unit === "wall-clock-ms") {
        throw new WorkerCoordinationError("BUDGET_UNIT_MISMATCH", "Wall-clock usage is derived from worker start time");
      }
      const nextMeasurement = monotonicBudgetMeasurement(current.measurement, measurement);
      const nextProviderRemaining = monotonicProviderRemaining(
        current.providerRemaining,
        providerRemaining,
      );
      const now = this.now();
      const thresholdCandidate: WorkerBudgetRecord = {
        ...current,
        measurement: nextMeasurement,
        providerRemaining: nextProviderRemaining,
      };
      const nextEnforcement = observedBudgetEnforcement(thresholdCandidate, now);
      const changed = canonicalJson({
        measurement: current.measurement,
        providerRemaining: current.providerRemaining,
        enforcement: current.enforcement,
      }) !== canonicalJson({
        measurement: nextMeasurement,
        providerRemaining: nextProviderRemaining,
        enforcement: nextEnforcement,
      });
      if (!changed) {
        const result = this.budgetResult(
          input.mutationId,
          "budget-observe",
          input.subjectId,
          current,
          false,
        );
        await this.persistBudgetReceipt(result, requestHash, {
          audits: [this.budgetAudit(input, "budget-observe", subject, "STALE_IGNORED")],
        });
        return result;
      }

      const budget = WorkerBudgetRecordSchema.parse({
        ...thresholdCandidate,
        enforcement: nextEnforcement,
        updatedAt: now,
      });
      const updated = OwnershipSubjectSchema.parse({ ...subject, budget, updatedAt: now });
      const result = this.budgetResult(
        input.mutationId,
        "budget-observe",
        input.subjectId,
        budget,
        true,
      );
      await this.persistBudgetReceipt(result, requestHash, {
        subjects: [updated],
        audits: [this.budgetAudit(input, "budget-observe", updated, "OBSERVED")],
      });
      this.notifyBudgetUpdate(input.subjectId, budget);
      return result;
    });
  }

  async adjustBudget(input: AdjustBudgetInput): Promise<WorkerBudgetMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const expectedRevision = z.number().int().positive().parse(input.expectedRevision);
      const direction = WorkerBudgetAdjustmentDirectionSchema.parse(input.direction);
      const amount = z.number().finite().positive().parse(input.amount);
      const requestHash = hashBudgetRequest({
        subjectId: input.subjectId,
        expectedRevision,
        direction,
        amount,
        reason: input.reason,
      });
      const replay = this.replayBudget(input.mutationId, "budget-adjust", requestHash);
      if (replay !== undefined) return replay;
      const subject = this.requireBudgetableSubject(input.subjectId);
      const current = this.requireBudget(subject);
      this.assertBudgetRevision(current, expectedRevision);
      const allocated = current.declaration.allocation;
      const adjustedAmount = direction === "extend"
        ? allocated.amount + amount
        : allocated.amount - amount;
      const allocation = WorkerBudgetAllocationSchema.safeParse({
        unit: allocated.unit,
        amount: adjustedAmount,
      });
      if (!allocation.success) {
        throw new WorkerCoordinationError(
          "BUDGET_ADJUSTMENT_INVALID",
          `Cannot ${direction} ${allocated.unit} budget by ${amount}: ${z.prettifyError(allocation.error)}`,
        );
      }

      const now = this.now();
      const candidate: WorkerBudgetRecord = {
        ...wallClockBudgetAt(current, subject.origin.createdAt, now),
        declaration: { ...current.declaration, allocation: allocation.data },
        revision: current.revision + 1,
        enforcement: { state: "active" },
        updatedAt: now,
      };
      const budget = WorkerBudgetRecordSchema.parse({
        ...candidate,
        enforcement: workerBudgetThresholdEnforcement(candidate, now),
      });
      const updated = OwnershipSubjectSchema.parse({ ...subject, budget, updatedAt: now });
      const result = this.budgetResult(
        input.mutationId,
        "budget-adjust",
        input.subjectId,
        budget,
        true,
      );
      await this.persistBudgetReceipt(result, requestHash, {
        subjects: [updated],
        audits: [this.budgetAudit(input, "budget-adjust", updated, direction.toUpperCase())],
      });
      this.notifyBudgetUpdate(input.subjectId, budget);
      return result;
    });
  }

  async advanceBudgetEnforcement(
    input: AdvanceBudgetEnforcementInput,
  ): Promise<WorkerBudgetMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const expectedRevision = z.number().int().positive().parse(input.expectedRevision);
      const state = z.enum(["soft-notified", "hard-stop-requested"]).parse(input.state);
      const requestHash = hashBudgetRequest({
        subjectId: input.subjectId,
        expectedRevision,
        state,
        reason: input.reason,
      });
      const replay = this.replayBudget(input.mutationId, "budget-enforce", requestHash);
      if (replay !== undefined) return replay;
      const subject = this.requireBudgetableSubject(input.subjectId);
      const current = this.requireBudget(subject);
      this.assertBudgetRevision(current, expectedRevision);
      if (current.enforcement.state === state) {
        const result = this.budgetResult(
          input.mutationId,
          "budget-enforce",
          input.subjectId,
          current,
          false,
        );
        await this.persistBudgetReceipt(result, requestHash, {
          audits: [this.budgetAudit(input, "budget-enforce", subject, "ALREADY_RECORDED")],
        });
        return result;
      }
      if (!workerBudgetEnforcementTransitionAllowed(current.enforcement.state, state)) {
        throw new WorkerCoordinationError(
          "BUDGET_ENFORCEMENT_INVALID",
          `Budget enforcement cannot move from ${current.enforcement.state} to ${state}`,
        );
      }

      const now = this.now();
      const enforcement: WorkerBudgetEnforcement = state === "soft-notified"
        ? {
            state,
            revision: current.revision,
            reachedAt: enforcementReachedAt(current.enforcement),
            notifiedAt: now,
          }
        : {
            state,
            revision: current.revision,
            reachedAt: enforcementReachedAt(current.enforcement),
            stopRequestedAt: now,
          };
      const budget = WorkerBudgetRecordSchema.parse({
        ...current,
        enforcement,
        updatedAt: now,
      });
      const updated = OwnershipSubjectSchema.parse({ ...subject, budget, updatedAt: now });
      const result = this.budgetResult(
        input.mutationId,
        "budget-enforce",
        input.subjectId,
        budget,
        true,
      );
      await this.persistBudgetReceipt(result, requestHash, {
        subjects: [updated],
        audits: [this.budgetAudit(input, "budget-enforce", updated, state.toUpperCase())],
      });
      this.notifyBudgetUpdate(input.subjectId, budget);
      return result;
    });
  }

  listAudits(subjectId?: string): OwnershipAuditRecord[] {
    return this.audits.filter((entry) => subjectId === undefined || entry.subjectId === subjectId);
  }

  listCheckpoints(workerId?: string, state?: CheckpointRequest["state"]): CheckpointRequest[] {
    return [...this.checkpoints.values()].filter(
      (entry) =>
        (workerId === undefined || entry.workerId === workerId)
        && (state === undefined || entry.state === state),
    );
  }

  getCheckpoint(workerId: string, correlationId: string): CheckpointRequest | undefined {
    return this.checkpoints.get(checkpointKey(workerId, correlationId));
  }

  workerEventSummary(workerId: string): WorkerEventSummary {
    return this.eventSummaries.get(workerId) ?? { unresolvedCount: 0, lastOrdinal: 0 };
  }

  async registerSubject(input: RegisterSubjectInput): Promise<OwnershipMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const actor = ControllerIdentitySchema.parse(input.actor);
      const controller = input.controller === undefined
        ? undefined
        : ControllerIdentitySchema.parse(input.controller);
      const subjectKind = input.subjectKind ?? "worker";
      const declaration = input.budget === undefined
        ? undefined
        : WorkerBudgetDeclarationSchema.parse(input.budget);
      if (declaration !== undefined && subjectKind !== "worker") {
        throw new WorkerCoordinationError(
          "BUDGET_UNSUPPORTED_SUBJECT",
          "Scoped usage budgets can be declared only for worker subjects",
        );
      }
      const requestHash = hashRegisterSubjectInput({
        ...input,
        actor,
        subjectKind,
        ...(controller === undefined ? {} : { controller }),
        ...(declaration === undefined ? {} : { budget: declaration }),
      });
      const replay = this.replayRegistration(input.mutationId, requestHash);
      if (replay !== undefined) return replay;
      const existing = this.subjects.get(input.subjectId);
      if (existing !== undefined) {
        if (canonicalJson(existing.origin) !== canonicalJson(input.origin)) {
          throw new WorkerCoordinationError(
            "IMMUTABLE_ORIGIN_MISMATCH",
            `Subject ${input.subjectId} origin cannot change`,
          );
        }
        if (declaration !== undefined && existing.subjectKind !== "worker") {
          throw new WorkerCoordinationError(
            "BUDGET_UNSUPPORTED_SUBJECT",
            "Scoped usage budgets can be declared only for worker subjects",
          );
        }
        if (
          declaration !== undefined
          && existing.budget !== undefined
          && canonicalJson(existing.budget.declaration) !== canonicalJson(declaration)
        ) {
          throw new WorkerCoordinationError(
            "BUDGET_ALREADY_DECLARED",
            `Subject ${input.subjectId} already has a different budget declaration`,
          );
        }
        const now = this.now();
        const attachedBudget = declaration !== undefined && existing.budget === undefined
          ? createWorkerBudgetRecord(declaration, now)
          : undefined;
        const updated = attachedBudget === undefined
          ? existing
          : OwnershipSubjectSchema.parse({ ...existing, budget: attachedBudget, updatedAt: now });
        const result = this.result(input.mutationId, "register", [{
          subjectId: existing.subjectId,
          code: existing.lease.controller?.controllerId === controller?.controllerId
            ? "ALREADY_CONTROLLED"
            : "NOT_ELIGIBLE",
          leaseVersion: existing.lease.version,
          ...(existing.lease.controller !== undefined
            ? { currentController: existing.lease.controller }
            : {}),
          leaseExpiresAt: existing.lease.expiresAt,
        }]);
        await this.persistReceipt(input.mutationId, "register", result, {
          ...(attachedBudget === undefined ? {} : { subjects: [updated] }),
          ...(attachedBudget === undefined
            ? {}
            : {
                audits: [this.budgetAudit(
                  input,
                  "budget-declare",
                  updated,
                  "DECLARED_DURING_REGISTRATION",
                )],
              }),
        }, requestHash);
        if (attachedBudget !== undefined) {
          this.notifyBudgetUpdate(input.subjectId, attachedBudget);
        }
        return result;
      }

      const now = this.now();
      const token = controller === undefined ? undefined : this.issueToken();
      const budget = declaration === undefined
        ? undefined
        : createWorkerBudgetRecord(declaration, now);
      const subject = OwnershipSubjectSchema.parse({
        schemaVersion: WORKER_COORDINATION_SCHEMA_VERSION,
        subjectId: input.subjectId,
        subjectKind,
        origin: input.origin,
        lifecycle: input.lifecycle,
        resources: input.resources,
        ...(budget === undefined ? {} : { budget }),
        lease: {
          leaseId: this.id(),
          version: 1,
          state: controller === undefined ? "orphaned" : "active",
          ...(controller === undefined ? {} : { controller, tokenHash: hashToken(token!) }),
          issuedAt: now,
          renewedAt: now,
          expiresAt: controller === undefined ? now : this.after(now, this.leaseDurationMs),
          ...(controller === undefined ? { orphanedAt: now, reason: input.reason } : {}),
        },
        decisionGate: { state: "none" },
        updatedAt: now,
      });
      const outcome: OwnershipOutcome = {
        subjectId: subject.subjectId,
        code: controller === undefined ? "ORPHANED" : "ACQUIRED",
        leaseVersion: 1,
        ...(token === undefined ? {} : { leaseToken: token }),
        ...(controller === undefined ? {} : { currentController: controller }),
        leaseExpiresAt: subject.lease.expiresAt,
      };
      const audit = this.audit(
        input.mutationId,
        "register",
        subject,
        actor,
        input.reason,
        undefined,
        controller,
        undefined,
        subject.lease.state,
        outcome.code,
      );
      const result = this.result(input.mutationId, "register", [outcome]);
      await this.persistReceipt(input.mutationId, "register", result, {
        subjects: [subject],
        audits: [
          audit,
          ...(budget === undefined
            ? []
            : [this.budgetAudit(
                input,
                "budget-declare",
                subject,
                "DECLARED_DURING_REGISTRATION",
              )]),
        ],
        ...(controller === undefined
          ? {}
          : { liveness: [this.connectedObservation(controller, now, "subject registration")] }),
      }, requestHash);
      if (budget !== undefined) this.notifyBudgetUpdate(input.subjectId, budget);
      return result;
    });
  }

  async acquire(input: AcquireInput): Promise<OwnershipMutationResult> {
    return this.ownershipMutation("acquire", input, (subject, now) => {
      if (TERMINAL_WORKER_LIFECYCLES.has(subject.lifecycle)) {
        return { subject, outcome: this.outcome(subject, "WORKER_TERMINAL") };
      }
      if (isControlled(subject)) {
        if (subject.lease.controller?.controllerId === input.controller.controllerId) {
          return this.withNewController(subject, input.controller, now, "ALREADY_CONTROLLED");
        }
        return this.contested(subject, input.actor, input.reason, now);
      }
      if (subject.lease.state === "orphaned" || subject.lease.state === "expired") {
        return { subject, outcome: this.outcome(subject, "NOT_ELIGIBLE") };
      }
      return this.withNewController(subject, input.controller, now, "ACQUIRED");
    });
  }

  async renew(input: AuthenticatedLeaseInput): Promise<OwnershipMutationResult> {
    return this.authenticatedOwnershipMutation("renew", input, (subject, now) => {
      const renewed = this.renewed(subject, now);
      return { subject: renewed, outcome: this.outcome(renewed, "ALREADY_CONTROLLED") };
    });
  }

  /** Any authenticated controller call uses this same renewal path. */
  async authenticatedCall(input: AuthenticatedLeaseInput): Promise<OwnershipMutationResult> {
    return this.renew(input);
  }

  async release(input: AuthenticatedLeaseInput): Promise<OwnershipMutationResult> {
    return this.authenticatedOwnershipMutation("release", input, (subject, now) => {
      const released: OwnershipSubject = {
        ...subject,
        lease: {
          ...subject.lease,
          state: "released",
          tokenHash: undefined,
          releasedAt: now,
          reason: input.reason,
          contest: undefined,
        },
        updatedAt: now,
      };
      return { subject: released, outcome: this.outcome(released, "RELEASED") };
    });
  }

  async transfer(input: TransferInput): Promise<OwnershipMutationResult> {
    return this.authenticatedOwnershipMutation("transfer", input, (subject, now) =>
      this.withNewController(subject, input.newController, now, "TRANSFERRED"));
  }

  async adopt(input: AdoptInput): Promise<OwnershipMutationResult> {
    return this.ownershipMutation("adopt", input, (subject, now) => {
      if (TERMINAL_WORKER_LIFECYCLES.has(subject.lifecycle)) {
        return { subject, outcome: this.outcome(subject, "WORKER_TERMINAL") };
      }
      if (isControlled(subject)) return this.contested(subject, input.actor, input.reason, now);
      if (subject.lease.state !== "orphaned" && subject.lease.state !== "expired") {
        return { subject, outcome: this.outcome(subject, "NOT_ELIGIBLE") };
      }
      return this.withNewController(subject, input.newController, now, "ACQUIRED");
    });
  }

  /**
   * Atomically acquires every named recovery candidate or changes none of them.
   *
   * Eligibility is rechecked inside the substrate's exclusive section. Successful subjects,
   * audits, controller liveness, and the idempotency receipt share one append transaction, and
   * in-memory visibility changes only after that append succeeds.
   */
  async adoptBatch(input: AdoptBatchInput): Promise<AdoptBatchResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayAdoptBatch(input.mutationId);
      if (replay !== undefined) return replay;
      const actor = ControllerIdentitySchema.parse(input.actor);
      const newController = ControllerIdentitySchema.parse(input.newController);
      const now = this.now();
      const seen = new Set<string>();
      const candidates: Array<{
        original: OwnershipSubject;
        current: OwnershipSubject;
      }> = [];
      const failures = new Map<string, OwnershipOutcome>();

      for (const member of input.members) {
        if (seen.has(member.subjectId)) {
          throw new Error(`Atomic adoption batch contains duplicate subject ${member.subjectId}`);
        }
        seen.add(member.subjectId);
        const original = this.requireSubject(member.subjectId);
        const current = this.expiredCopy(original, now);
        candidates.push({ original, current });
        if (member.expectedLease && (current.lease.controller?.controllerId !== member.expectedLease.controllerId || current.lease.version !== member.expectedLease.version)) {
          failures.set(member.subjectId, this.outcome(current, "OWNERSHIP_LOST")); continue;
        }
        if (TERMINAL_WORKER_LIFECYCLES.has(current.lifecycle)) {
          failures.set(member.subjectId, this.outcome(current, "WORKER_TERMINAL"));
          continue;
        }
        if (isControlled(current)) {
          failures.set(member.subjectId, this.outcome(
            current,
            "LEASE_CONFLICT",
            `controlled by ${current.lease.controller?.controllerId ?? "unknown"} until ${current.lease.expiresAt}`,
          ));
          continue;
        }
        const eligible = member.mode === "adopt"
          ? current.lease.state === "orphaned" || current.lease.state === "expired"
          : current.lease.state === "released";
        if (!eligible) failures.set(member.subjectId, this.outcome(current, "NOT_ELIGIBLE"));
      }

      if (failures.size > 0) {
        const outcomes = candidates.map(({ current }) =>
          failures.get(current.subjectId) ?? this.outcome(
            current,
            "NOT_ELIGIBLE",
            "atomic adoption aborted because another batch member was ineligible",
          ));
        const result = this.adoptBatchResult(input.mutationId, false, outcomes);
        await this.persistReceipt(input.mutationId, "adopt", result, {});
        return result;
      }

      const changed: OwnershipSubject[] = [];
      const outcomes: OwnershipOutcome[] = [];
      const audits: OwnershipAuditRecord[] = [];
      for (const { original, current } of candidates) {
        const next = this.withNewController(current, newController, now, "ACQUIRED");
        changed.push(next.subject);
        outcomes.push(next.outcome);
        audits.push(this.audit(
          input.mutationId,
          "adopt",
          next.subject,
          actor,
          input.reason,
          original.lease.controller,
          next.subject.lease.controller,
          original.lease.state,
          next.subject.lease.state,
          next.outcome.code,
        ));
      }
      const result = this.adoptBatchResult(input.mutationId, true, outcomes);
      await this.persistReceipt(input.mutationId, "adopt", adoptionReceipt(result, input.credentialDelivery), {
        subjects: changed,
        audits,
        ...(changed.length === 0
          ? {}
          : { liveness: [this.connectedObservation(newController, now, "atomic adopt call")] }),
      });
      return result;
    });
  }

  /**
   * Moves every named worker onto one controller, or moves none of them, and says why in one
   * durable record.
   *
   * This is the operator's own authority, not a controller's: the workers may be held by a live
   * orchestrator that neither consented nor is running, so there is no token to present and none
   * is asked for. What makes that safe is the same thing that makes every other transfer safe —
   * {@link withNewController} bumps the lease version and replaces the token hash, so the previous
   * holder's next authenticated call fails with the ordinary stale-lease answer rather than
   * silently continuing to drive a worker it no longer owns.
   *
   * A worker that has reached a terminal lifecycle, and anything that is not a worker, aborts the
   * whole batch. Partial handoff is the one outcome this must never produce: half a wave under a
   * new orchestrator and half under the old one is a fleet nobody can reason about, and the
   * operator has no way to see it happened.
   */
  async handoffBatch(input: HandoffBatchInput): Promise<HandoffBatchResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const requestHash = hashHandoffRequest(input);
      const replay = this.replayHandoffBatch(
        input.mutationId,
        requestHash,
        legacyHashHandoffRequest(input),
      );
      if (replay !== undefined) return replay;
      const actor = ControllerIdentitySchema.parse(input.actor);
      const recipient = ControllerIdentitySchema.parse(input.recipient);
      const now = this.now();
      const seen = new Set<string>();
      const candidates: Array<{
        prior?: OwnershipSubject;
        current: OwnershipSubject;
        name?: string;
      }> = [];
      const failures = new Map<string, OwnershipOutcome>();

      for (const member of input.members) {
        if (seen.has(member.subjectId)) {
          throw new Error(`Directed handoff batch contains duplicate subject ${member.subjectId}`);
        }
        seen.add(member.subjectId);
        const existing = this.subjects.get(member.subjectId);
        if (existing === undefined && member.register === undefined) {
          throw new WorkerCoordinationError(
            "SUBJECT_NOT_FOUND",
            `Subject ${member.subjectId} has no lease record and the handoff carried no registration for it`,
          );
        }
        const current = existing === undefined
          ? this.unownedSubject(member.subjectId, member.register!, now)
          : this.expiredCopy(existing, now);
        candidates.push({
          ...(existing === undefined ? {} : { prior: existing }),
          current,
          ...(member.name === undefined ? {} : { name: member.name }),
        });
        if (current.subjectKind !== "worker") {
          failures.set(member.subjectId, this.outcome(
            current,
            "NOT_ELIGIBLE",
            "only workers can be handed off; an orchestrator is a controller, not a subject of one",
          ));
          continue;
        }
        const observed = input.observeLifecycle?.(member.subjectId);
        const terminal = TERMINAL_WORKER_LIFECYCLES.has(current.lifecycle)
          || (observed !== undefined && TERMINAL_WORKER_LIFECYCLES.has(observed));
        if (terminal) {
          failures.set(member.subjectId, this.outcome(current, "WORKER_TERMINAL"));
        }
      }

      if (failures.size > 0) {
        const outcomes = candidates.map(({ current }) =>
          failures.get(current.subjectId) ?? this.outcome(
            current,
            "NOT_ELIGIBLE",
            "directed handoff aborted because another batch member was ineligible",
        ));
        const result = this.handoffBatchResult(input.mutationId, false, outcomes);
        await this.persistReceipt(input.mutationId, "handoff", result, {}, requestHash);
        return result;
      }

      const changed: OwnershipSubject[] = [];
      const outcomes: OwnershipOutcome[] = [];
      const audits: OwnershipAuditRecord[] = [];
      const manifest: HandoffManifestEntry[] = [];
      for (const { prior, current, name } of candidates) {
        const code = prior === undefined
          ? "ACQUIRED"
          : current.lease.controller?.controllerId === recipient.controllerId
            ? "ALREADY_CONTROLLED"
            : "TRANSFERRED";
        const next = this.withNewController(current, recipient, now, code);
        changed.push(next.subject);
        outcomes.push(next.outcome);
        audits.push(this.audit(
          input.mutationId,
          "handoff",
          next.subject,
          actor,
          input.reason,
          prior?.lease.controller,
          next.subject.lease.controller,
          prior?.lease.state,
          next.subject.lease.state,
          next.outcome.code,
        ));
        manifest.push({
          workerId: current.subjectId,
          taskId: current.origin.taskId,
          ...(current.origin.waveId === undefined ? {} : { waveId: current.origin.waveId }),
          ...(name === undefined ? {} : { name }),
          ...(current.resources.worktreePath === undefined
            ? {}
            : { worktreePath: current.resources.worktreePath }),
          lifecycle: current.lifecycle,
          ...(prior?.lease.controller === undefined
            ? {}
            : { priorControllerId: prior.lease.controller.controllerId }),
        });
      }
      const handoff = WorkerHandoffSchema.parse({
        schemaVersion: WORKER_COORDINATION_SCHEMA_VERSION,
        handoffId: input.handoffId ?? this.id(),
        recipient,
        recipientSessionId: input.recipientSessionId,
        issuedBy: actor,
        directive: input.directive,
        manifest,
        issuedAt: now,
        state: "pending",
      });
      const result = this.handoffBatchResult(input.mutationId, true, outcomes, handoff);
      await this.persistReceipt(input.mutationId, "handoff", result, {
        subjects: changed,
        audits,
        liveness: [this.connectedObservation(recipient, now, "directed worker handoff")],
        handoffs: [handoff],
      }, requestHash);
      return result;
    });
  }

  /** Every handoff the broker still holds, newest last, optionally narrowed to one recipient. */
  listHandoffs(filter: { controllerId?: string; state?: WorkerHandoff["state"] } = {}): WorkerHandoff[] {
    return [...this.handoffs.values()]
      .filter((handoff) =>
        (filter.controllerId === undefined || handoff.recipient.controllerId === filter.controllerId)
        && (filter.state === undefined || handoff.state === filter.state))
      .sort((left, right) => left.issuedAt.localeCompare(right.issuedAt));
  }

  /**
   * Read one oldest-first page without changing delivery state. The caller supplies the finite
   * limit; `worker_events` owns its public page cap. Repeating this read intentionally repeats the
   * same handoffs until the recipient explicitly acknowledges them.
   */
  pendingHandoffs(input: {
    controllerId: string;
    limit: number;
  }): WorkerHandoff[] {
    this.assertReady();
    if (!Number.isInteger(input.limit) || input.limit < 1) {
      throw new RangeError("Handoff page limit must be a positive integer");
    }
    return this.listHandoffs({ controllerId: input.controllerId, state: "pending" })
      .slice(0, input.limit);
  }

  /**
   * Durably acknowledge handoffs previously delivered to one controller.
   *
   * The operation is idempotent. A lost acknowledgement response is safe because the recipient
   * already received the directive before it could name the handoff here; retrying returns the
   * same terminal records without another append. Unknown and foreign IDs fail the whole batch.
   */
  async acknowledgeHandoffs(input: {
    controllerId: string;
    handoffIds: readonly string[];
  }): Promise<WorkerHandoff[]> {
    return this.exclusive(async () => {
      this.assertReady();
      const handoffIds = [...new Set(input.handoffIds)];
      if (handoffIds.length === 0) return [];
      const records = handoffIds.map((handoffId) => {
        const handoff = this.handoffs.get(handoffId);
        if (handoff === undefined || handoff.recipient.controllerId !== input.controllerId) {
          throw new WorkerCoordinationError(
            "HANDOFF_NOT_FOUND",
            `handoff ${handoffId} is not pending for controller ${input.controllerId}`,
          );
        }
        return handoff;
      });
      const now = this.now();
      const changed = records
        .filter((handoff) => handoff.state === "pending")
        .map((handoff) => WorkerHandoffSchema.parse({
          ...handoff,
          state: "acknowledged",
          acknowledgedAt: now,
        }));
      if (changed.length > 0) await this.commit({ handoffs: changed });
      const changedById = new Map(changed.map((handoff) => [handoff.handoffId, handoff]));
      return records.map((handoff) => changedById.get(handoff.handoffId) ?? handoff);
    });
  }

  async observeControllerLiveness(input: {
    mutationId: string;
    actor: ControllerIdentity;
    controller: ControllerIdentity;
    state: "connected" | "disconnected";
    reason: string;
    session?: ControllerLiveness["session"];
  }): Promise<OwnershipMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayOwnership(input.mutationId, "liveness");
      if (replay !== undefined) return replay;
      const now = this.now();
      const entry = ControllerLivenessSchema.parse({
        controller: ControllerIdentitySchema.parse(input.controller),
        state: input.state,
        observedAt: now,
        reason: input.reason,
        ...(input.session === undefined ? {} : { session: input.session }),
      });
      // Evaluate the outgoing session observation before replacing it. A resume after grace
      // cannot resurrect an expired token simply because expiry had not yet been persisted.
      const subjects = [...this.subjects.values()]
        .filter((subject) => subject.lease.controller?.controllerId === input.controller.controllerId)
        .map((subject) => input.session !== undefined && controllerLiveness(subject, this.liveness)?.session === undefined
          ? subject : this.expiredCopy(subject, now));
      const outcomes = subjects.map((subject) => {
        const projected = observedLeaseCopy(subject, entry, now, this.leaseDurationMs, this.gracePeriodMs);
        return this.outcome(projected, isControlled(projected) ? "ALREADY_CONTROLLED" : "ORPHANED");
      });
      const result = this.result(input.mutationId, "liveness", outcomes);
      await this.commitWithReceipt(result, { liveness: [entry],
        subjects: subjects.filter((subject) => subject.lease.state === "orphaned") });
      return result;
    });
  }

  async expireLeases(input: {
    mutationId: string;
    actor?: ControllerIdentity;
    reason: string;
  }): Promise<OwnershipMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayOwnership(input.mutationId, "expire");
      if (replay !== undefined) return replay;
      const now = this.now();
      const actor = input.actor ?? BROKER_ACTOR;
      const changed: OwnershipSubject[] = [];
      const audits: OwnershipAuditRecord[] = [];
      const outcomes: OwnershipOutcome[] = [];
      for (const subject of this.subjects.values()) {
        if (!this.isExpired(subject, now)) continue;
        const priorController = subject.lease.controller;
        const expired: OwnershipSubject = {
          ...subject,
          lease: {
            ...subject.lease,
            state: "expired",
            tokenHash: undefined,
            reason: input.reason,
            contest: undefined,
          },
          updatedAt: now,
        };
        const orphaned: OwnershipSubject = {
          ...expired,
          lease: { ...expired.lease, state: "orphaned", orphanedAt: now },
        };
        changed.push(orphaned);
        outcomes.push(this.outcome(orphaned, "ORPHANED"));
        audits.push(
          this.audit(
            input.mutationId,
            "expire",
            expired,
            actor,
            input.reason,
            priorController,
            priorController,
            subject.lease.state,
            "expired",
            "LEASE_EXPIRED",
          ),
          this.audit(
            input.mutationId,
            "expire",
            orphaned,
            actor,
            input.reason,
            priorController,
            priorController,
            "expired",
            "orphaned",
            "ORPHANED",
          ),
        );
      }
      const result = this.result(input.mutationId, "expire", outcomes);
      await this.commitWithReceipt(result, { subjects: changed, audits });
      return result;
    });
  }

  async updateLifecycle(input: AuthenticatedLeaseInput & {
    subjectId: string;
    lifecycle: WorkerLifecycle;
  }): Promise<OwnershipMutationResult> {
    return this.authenticatedOwnershipMutation(
      "lifecycle",
      { ...input, selector: { scope: "single", subjectId: input.subjectId } },
      (subject, now) => {
        const updated = { ...subject, lifecycle: input.lifecycle, updatedAt: now };
        return { subject: updated, outcome: this.outcome(updated, "ALREADY_CONTROLLED") };
      },
    );
  }

  /**
   * Reconcile durable bookkeeping with broker-observed process state.
   *
   * This internal broker boundary repairs stale terminal bookkeeping for a process the registry
   * still owns and records terminal state only after the registry has observed exit.
   */
  async reconcileLifecycle(input: {
    mutationId: string;
    subjectId: string;
    lifecycle: WorkerLifecycle;
    reason: string;
  }): Promise<OwnershipSubject> {
    return this.exclusive(async () => {
      this.assertReady();
      const subject = this.requireSubject(input.subjectId);
      if (subject.lifecycle === input.lifecycle) return this.expiredCopy(subject, this.now());
      const updated = OwnershipSubjectSchema.parse({
        ...subject,
        lifecycle: input.lifecycle,
        updatedAt: this.now(),
      });
      await this.commit({
        subjects: [updated],
        audits: [this.audit(
          input.mutationId,
          "lifecycle",
          updated,
          BROKER_ACTOR,
          input.reason,
          subject.lease.controller,
          subject.lease.controller,
          subject.lease.state,
          subject.lease.state,
          "RECONCILED",
        )],
      });
      return this.expiredCopy(updated, this.now());
    });
  }

  async submitEvent(input: EventSubmissionInput): Promise<EventAck> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayAck(input.mutationId, "event-submit");
      if (replay !== undefined) return replay;
      let serialized: string;
      try {
        const encoded = JSON.stringify(input.event);
        if (encoded === undefined) throw new Error("payload is not JSON-serializable");
        serialized = encoded;
      } catch (error) {
        return this.rejectEvent(
          input.mutationId,
          eventIdOf(input.event),
          "INVALID_EVENT",
          error instanceof Error ? error.message : "payload is not JSON-serializable",
        );
      }
      const payloadBytes = Buffer.byteLength(serialized, "utf8");
      if (payloadBytes > WORKER_EVENT_LIMITS.payloadBytes) {
        return this.rejectEvent(
          input.mutationId,
          eventIdOf(input.event),
          "PAYLOAD_LIMIT_EXCEEDED",
          `event payload is ${payloadBytes} bytes; limit is ${WORKER_EVENT_LIMITS.payloadBytes} bytes`,
        );
      }
      const parsed = WorkerEventSchema.safeParse(input.event);
      if (!parsed.success) {
        const issue = parsed.error.issues[0];
        const field = issue?.path.join(".") || "event";
        return this.rejectEvent(
          input.mutationId,
          eventIdOf(input.event),
          issue?.code === "too_big" ? "FIELD_LIMIT_EXCEEDED" : "INVALID_EVENT",
          `${field}: ${issue?.message ?? "invalid event"}`,
        );
      }
      const event = parsed.data;
      const prior = this.events.get(event.eventId);
      if (prior !== undefined) {
        const same = prior.submissionHash === hashEvent(event);
        return this.recordAck(input.mutationId, "event-submit", {
          code: same ? "duplicate" : "rejected",
          eventId: event.eventId,
          sequence: event.sequence,
          ...(!same
            ? { errorCode: "EVENT_ID_COLLISION", message: "eventId already names different payload" }
            : {}),
        });
      }
      const subject = this.subjects.get(event.workerId);
      if (subject === undefined) {
        return this.rejectEvent(input.mutationId, event.eventId, "SUBJECT_NOT_FOUND", "worker not registered");
      }
      if (
        event.taskId !== subject.origin.taskId
        || event.waveId !== subject.origin.waveId
      ) {
        return this.rejectEvent(
          input.mutationId,
          event.eventId,
          "TASK_IDENTITY_MISMATCH",
          "event task/wave identity does not match immutable worker origin",
        );
      }
      const now = this.now();
      const currentSubject = this.expiredCopy(subject, now);
      const auth = this.authCode(
        currentSubject,
        input.controller,
        input.leaseToken,
        event.controllerLeaseVersion,
        now,
      );
      if (auth !== undefined) {
        return this.rejectEvent(
          input.mutationId,
          event.eventId,
          auth,
          authMessage(auth, currentSubject),
          undefined,
          undefined,
          currentSubject === subject ? {} : { subjects: [currentSubject] },
        );
      }
      if (this.rateCount(event.workerId, now) >= this.eventRateLimit) {
        return this.rejectEvent(
          input.mutationId,
          event.eventId,
          "RATE_LIMITED",
          `worker event rate exceeds ${this.eventRateLimit} per ${this.eventRateWindowMs}ms`,
        );
      }

      const workerEvents = [...this.events.values()].filter((entry) => entry.workerId === event.workerId);
      const lastSequence = workerEvents.reduce((highest, entry) => Math.max(highest, entry.sequence), 0);
      const expected = lastSequence + 1;
      if (event.sequence < expected) {
        if (event.kind === "PROGRESS") {
          return this.recordAck(input.mutationId, "event-submit", {
            code: "superseded",
            eventId: event.eventId,
            sequence: event.sequence,
            expectedSequence: expected,
            message: "older progress sequence already superseded",
          });
        }
        return this.rejectEvent(
          input.mutationId,
          event.eventId,
          "SEQUENCE_OUT_OF_ORDER",
          `sequence ${event.sequence} is behind expected ${expected}`,
          event.sequence,
          expected,
        );
      }

      const changedEvents: StoredWorkerEvent[] = [];
      const supersededIds: string[] = [];
      let materialEvent = event;
      if (event.kind === "PROGRESS") {
        const previous = workerEvents
          .filter((entry) => entry.kind === "PROGRESS" && entry.state === "active")
          .sort((left, right) => right.sequence - left.sequence)[0];
        if (previous !== undefined) {
          materialEvent = mergeProgress(previous, event);
          changedEvents.push({
            ...previous,
            ordinal: this.ordinal(),
            state: "superseded",
            supersededBy: event.eventId,
            resolvedAt: now,
          });
          supersededIds.push(previous.eventId);
        }
      }

      const active = workerEvents.filter((entry) => entry.state === "active");
      const growth = event.kind === "PROGRESS" && supersededIds.length > 0 ? 0 : 1;
      if (active.length + growth > this.maxQueuedEventsPerWorker) {
        const evictable = active
          .filter((entry) => !isPinned(entry))
          .sort((left, right) => left.ordinal - right.ordinal)[0];
        if (evictable === undefined) {
          return this.rejectEvent(
            input.mutationId,
            event.eventId,
            "QUEUE_LIMIT_EXCEEDED",
            `worker queue limit ${this.maxQueuedEventsPerWorker} reached by pinned events`,
          );
        }
        changedEvents.push({
          ...evictable,
          ordinal: this.ordinal(),
          state: "closed",
          resolvedAt: now,
          resolvedBy: BROKER_ACTOR,
        });
      }

      const stored: StoredWorkerEvent = {
        ...materialEvent,
        ordinal: this.ordinal(),
        receivedAt: now,
        submissionHash: hashEvent(event),
        state: "active",
      };
      changedEvents.push(stored);
      const checkpoints: CheckpointRequest[] = [];
      let subjectUpdate = this.renewed(currentSubject, now);
      if (event.checkpointCorrelationId !== undefined) {
        const checkpoint = this.getCheckpoint(event.workerId, event.checkpointCorrelationId);
        if (
          event.kind !== "CHECKPOINT"
          || checkpoint === undefined
          || checkpoint.workerId !== event.workerId
          || checkpoint.state !== "pending"
        ) {
          return this.rejectEvent(
            input.mutationId,
            event.eventId,
            "CHECKPOINT_CORRELATION_INVALID",
            `no pending checkpoint ${event.checkpointCorrelationId} for worker`,
          );
        }
        checkpoints.push({
          ...checkpoint,
          state: "answered",
          answeredByEventId: event.eventId,
          answeredAt: now,
        });
        if (
          checkpoint.mode === "decision-gate"
          && subjectUpdate.decisionGate.state === "decision-gate"
          && subjectUpdate.decisionGate.correlationId === checkpoint.correlationId
        ) {
          subjectUpdate = {
            ...subjectUpdate,
            decisionGate: { state: "none" },
          };
        }
      }

      const ack: EventAck = {
        code: "accepted",
        eventId: event.eventId,
        sequence: event.sequence,
        ...(event.sequence > expected
          ? { expectedSequence: expected, sequenceGap: { expected, received: event.sequence } }
          : {}),
        ...(supersededIds.length === 0 ? {} : { supersededEventIds: supersededIds }),
      };
      await this.commitAck(input.mutationId, "event-submit", ack, {
        subjects: [subjectUpdate],
        events: changedEvents,
        checkpoints,
        liveness: [this.connectedObservation(input.controller, now, "authenticated event submission")],
      });
      return ack;
    });
  }

  async resolveEvent(input: EventResolutionInput): Promise<EventAck> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayAck(input.mutationId, "event-resolve");
      if (replay !== undefined) return replay;
      const event = this.events.get(input.eventId);
      if (event === undefined) {
        throw new WorkerCoordinationError("EVENT_NOT_FOUND", `Event ${input.eventId} not found`);
      }
      const subject = this.requireSubject(event.workerId);
      const now = this.now();
      const currentSubject = this.expiredCopy(subject, now);
      const auth = this.authCode(
        currentSubject,
        input.controller,
        input.leaseToken,
        currentSubject.lease.version,
        now,
      );
      if (auth !== undefined) {
        return this.rejectEvent(
          input.mutationId,
          input.eventId,
          auth,
          authMessage(auth, currentSubject),
          undefined,
          undefined,
          currentSubject === subject ? {} : { subjects: [currentSubject] },
          "event-resolve",
        );
      }
      const updated: StoredWorkerEvent = {
        ...event,
        ordinal: this.ordinal(),
        state: input.resolution,
        resolvedAt: now,
        resolvedBy: input.controller,
      };
      const renewed = this.renewed(currentSubject, now);
      const ack: EventAck = {
        code: "accepted",
        eventId: event.eventId,
        sequence: event.sequence,
      };
      await this.commitAck(input.mutationId, "event-resolve", ack, {
        subjects: [renewed],
        events: [updated],
        liveness: [this.connectedObservation(input.controller, now, "authenticated event resolution")],
        audits: [this.audit(
          input.mutationId,
          "event-resolve",
          subject,
          input.controller,
          input.reason,
          subject.lease.controller,
          subject.lease.controller,
          subject.lease.state,
          renewed.lease.state,
          input.resolution,
        )],
      });
      return ack;
    });
  }

  projectEvents(input: {
    cursor?: number;
    limit?: number;
    filter?: EventProjectionFilter;
  } = {}): EventProjection {
    this.assertReady();
    const cursor = input.cursor ?? 0;
    const limit = Math.min(Math.max(input.limit ?? this.maxProjectionPageSize, 1), this.maxProjectionPageSize);
    const filter = input.filter;
    const candidates = [...this.events.values()]
      .filter((event) => event.ordinal > cursor)
      .sort((left, right) => left.ordinal - right.ordinal);
    const matches = candidates
      .filter((event) => filter?.workerIds === undefined || filter.workerIds.includes(event.workerId))
      .filter((event) => filter?.taskId === undefined || event.taskId === filter.taskId)
      .filter((event) => filter?.waveId === undefined || event.waveId === filter.waveId)
      .filter((event) => filter?.severities === undefined || filter.severities.includes(event.severity))
      .filter((event) => filter?.kinds === undefined || filter.kinds.includes(event.kind))
      .filter((event) => {
        if (filter?.intervention === "any") return true;
        const unresolved = isPinned(event) && event.state === "active";
        if (filter?.intervention === "resolved") return isPinned(event) && !unresolved;
        if (filter?.intervention === "unresolved") return unresolved;
        return event.state === "active";
      });
    const page = matches.slice(0, limit);
    const hasMore = matches.length > page.length;
    return {
      events: page,
      nextCursor: hasMore
        ? page.at(-1)!.ordinal
        : candidates.at(-1)?.ordinal ?? cursor,
      hasMore,
    };
  }

  /**
   * Journal one automated modal answer as its own fsynced audit line.
   *
   * The lease renew that authenticated the `answer_modal` call already recorded actor and reason;
   * this record carries what that one cannot — which dialog (provider, kind, fingerprint) and which
   * enumerated answer was pressed — so the full "who answered what with what" survives restart in
   * the same log as every other authority change.
   */
  async recordModalAnswer(input: {
    workerId: string;
    controller: ControllerIdentity;
    provider: string;
    kind: string;
    fingerprint: string;
    answer: string;
    reason: string;
  }): Promise<void> {
    return this.exclusive(async () => {
      this.assertReady();
      const subject = this.requireSubject(input.workerId);
      await this.commit({
        audits: [this.audit(
          `modal-answer:${input.workerId}:${this.id()}`,
          "answer-modal",
          subject,
          input.controller,
          `provider=${input.provider} kind=${input.kind} fingerprint=${input.fingerprint} answer=${input.answer}: ${input.reason}`,
          undefined,
          undefined,
          undefined,
          undefined,
          "ANSWERED",
        )],
      });
    });
  }

  async requestCheckpoint(input: CheckpointRequestInput): Promise<CheckpointRequest> {
    return this.exclusive(async () => {
      this.assertReady();
      const controller = ControllerIdentitySchema.parse(input.controller);
      const mode = input.mode ?? "non-blocking";
      const requestHash = hashCheckpointRequest({
        correlationId: input.correlationId,
        workerId: input.workerId,
        requestedBy: controller,
        focus: input.focus,
        question: input.question,
        mode,
      });
      const receipt = this.receipts.get(input.mutationId);
      if (receipt !== undefined) {
        this.assertReceiptOperation(receipt, "checkpoint-request");
        const replay = CheckpointRequestSchema.parse(receipt.result);
        this.assertCheckpointReplay(replay, input.workerId, input.correlationId, requestHash);
        return replay;
      }
      const subject = this.requireSubject(input.workerId);
      const now = this.now();
      const currentSubject = this.expiredCopy(subject, now);
      const auth = this.authCode(
        currentSubject,
        input.controller,
        input.leaseToken,
        currentSubject.lease.version,
        now,
      );
      if (auth !== undefined) {
        if (currentSubject !== subject) await this.commit({ subjects: [currentSubject] });
        throw new WorkerCoordinationError(
          auth === "LEASE_TOKEN_INVALID"
            ? "LEASE_TOKEN_INVALID"
            : auth === "LEASE_EXPIRED"
              ? "LEASE_EXPIRED"
              : "OWNERSHIP_LOST",
          authMessage(auth, currentSubject),
        );
      }
      const prior = this.getCheckpoint(input.workerId, input.correlationId);
      if (prior !== undefined) {
        this.assertCheckpointReplay(prior, input.workerId, input.correlationId, requestHash);
        await this.persistReceipt(input.mutationId, "checkpoint-request", prior, {
          subjects: [this.renewed(currentSubject, now)],
          liveness: [this.connectedObservation(controller, now, "idempotent checkpoint request")],
        });
        return prior;
      }
      const checkpoint = CheckpointRequestSchema.parse({
        schemaVersion: WORKER_COORDINATION_SCHEMA_VERSION,
        correlationId: input.correlationId,
        workerId: input.workerId,
        requestHash,
        controllerLeaseVersion: subject.lease.version,
        requestedBy: controller,
        ...(input.focus === undefined ? {} : { focus: input.focus }),
        ...(input.question === undefined ? {} : { question: input.question }),
        mode,
        state: "pending",
        requestedAt: now,
      });
      const renewed = this.renewed(currentSubject, now);
      const subjectUpdate: OwnershipSubject = mode === "decision-gate"
        ? {
            ...renewed,
            decisionGate: {
              state: "decision-gate",
              correlationId: input.correlationId,
              pausedAt: now,
            },
          }
        : renewed;
      await this.persistReceipt(input.mutationId, "checkpoint-request", checkpoint, {
        subjects: [subjectUpdate],
        checkpoints: [checkpoint],
        liveness: [this.connectedObservation(controller, now, "authenticated checkpoint request")],
        audits: [this.audit(
          input.mutationId,
          "checkpoint-request",
          subject,
          controller,
          mode,
          subject.lease.controller,
          subject.lease.controller,
          subject.lease.state,
          subjectUpdate.lease.state,
          "REQUESTED",
        )],
      });
      return checkpoint;
    });
  }

  private assertCheckpointReplay(
    prior: CheckpointRequest,
    workerId: string,
    correlationId: string,
    requestHash: string,
  ): void {
    const priorHash = prior.requestHash ?? hashCheckpointRequest(prior);
    if (
      prior.workerId !== workerId
      || prior.correlationId !== correlationId
      || priorHash !== requestHash
    ) {
      throw new WorkerCoordinationError(
        "CHECKPOINT_IDENTITY_COLLISION",
        `checkpoint (${workerId}, ${correlationId}) collides with a different request`,
      );
    }
  }

  private async ownershipMutation(
    operation: "acquire" | "adopt",
    input: AcquireInput | AdoptInput,
    mutate: (
      subject: OwnershipSubject,
      now: string,
    ) => { subject: OwnershipSubject; outcome: OwnershipOutcome },
  ): Promise<OwnershipMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayOwnership(input.mutationId, operation);
      if (replay !== undefined) return replay;
      const selector = OwnershipSelectorSchema.parse(input.selector);
      const now = this.now();
      const selected = this.select(selector, now);
      const changed: OwnershipSubject[] = [];
      const outcomes: OwnershipOutcome[] = [];
      const audits: OwnershipAuditRecord[] = [];
      for (const original of selected) {
        const prior = this.expiredCopy(original, now);
        const next = mutate(prior, now);
        changed.push(next.subject);
        outcomes.push(next.outcome);
        audits.push(this.audit(
          input.mutationId,
          operation,
          next.subject,
          input.actor,
          input.reason,
          original.lease.controller,
          next.subject.lease.controller,
          original.lease.state,
          next.subject.lease.state,
          next.outcome.code,
        ));
      }
      const result = this.result(input.mutationId, operation, outcomes);
      const successfulController = operation === "acquire"
        ? (input as AcquireInput).controller
        : (input as AdoptInput).newController;
      const acquired = outcomes.some(
        (outcome) => outcome.code === "ACQUIRED" || outcome.code === "ALREADY_CONTROLLED",
      );
      await this.commitWithReceipt(result, {
        subjects: changed,
        audits,
        ...(acquired
          ? { liveness: [this.connectedObservation(successfulController, now, `${operation} call`)] }
          : {}),
      });
      return result;
    });
  }

  private async authenticatedOwnershipMutation(
    operation: "renew" | "release" | "transfer" | "lifecycle",
    input: AuthenticatedLeaseInput,
    mutate: (
      subject: OwnershipSubject,
      now: string,
    ) => { subject: OwnershipSubject; outcome: OwnershipOutcome },
  ): Promise<OwnershipMutationResult> {
    return this.exclusive(async () => {
      this.assertReady();
      const replay = this.replayOwnership(input.mutationId, operation);
      if (replay !== undefined) return replay;
      const now = this.now();
      const selected = this.select(OwnershipSelectorSchema.parse(input.selector), now);
      const changed: OwnershipSubject[] = [];
      const outcomes: OwnershipOutcome[] = [];
      const audits: OwnershipAuditRecord[] = [];
      for (const original of selected) {
        const subject = this.expiredCopy(original, now);
        const auth = this.authCode(
          subject,
          input.controller,
          this.tokenFor(input, subject.subjectId),
          input.leaseVersion,
          now,
        );
        if (auth !== undefined) {
          const outcome = this.outcome(
            subject,
            auth === "OWNERSHIP_LOST" || auth === "LEASE_TOKEN_INVALID"
              ? "OWNERSHIP_LOST"
              : "ORPHANED",
            authMessage(auth, subject),
          );
          changed.push(subject);
          outcomes.push(outcome);
          audits.push(this.audit(
            input.mutationId,
            operation,
            subject,
            input.actor,
            input.reason,
            original.lease.controller,
            subject.lease.controller,
            original.lease.state,
            subject.lease.state,
            outcome.code,
          ));
          continue;
        }
        const next = mutate(subject, now);
        changed.push(next.subject);
        outcomes.push(next.outcome);
        audits.push(this.audit(
          input.mutationId,
          operation,
          next.subject,
          input.actor,
          input.reason,
          original.lease.controller,
          next.subject.lease.controller,
          original.lease.state,
          next.subject.lease.state,
          next.outcome.code,
        ));
      }
      const result = this.result(input.mutationId, operation, outcomes);
      const authenticated = outcomes.some(
        (outcome) => outcome.code !== "OWNERSHIP_LOST" && outcome.code !== "ORPHANED",
      );
      await this.commitWithReceipt(result, {
        subjects: changed,
        audits,
        ...(authenticated
          ? { liveness: [this.connectedObservation(input.controller, now, `${operation} call`)] }
          : {}),
      });
      return result;
    });
  }

  private select(selector: OwnershipSelector, now: string): OwnershipSubject[] {
    const all = [...this.subjects.values()];
    if (selector.scope === "single") {
      return [this.requireSubject(selector.subjectId)];
    }
    if (selector.scope === "group") {
      return all.filter(
        (subject) =>
          (selector.taskId === undefined || subject.origin.taskId === selector.taskId)
          && (selector.waveId === undefined || subject.origin.waveId === selector.waveId),
      );
    }
    const observed = this.liveness.get(selector.controllerId);
    const disconnectedPastGrace = observed?.state === "disconnected"
      && Date.parse(now) >= Date.parse(observed.observedAt) + this.gracePeriodMs;
    return all.filter((subject) => {
      if (subject.lease.controller?.controllerId !== selector.controllerId) return false;
      if (disconnectedPastGrace) return true;
      return (subject.lease.state === "orphaned" || subject.lease.state === "expired")
        && Date.parse(now) >= Date.parse(subject.lease.expiresAt);
    });
  }

  private expiredCopy(subject: OwnershipSubject, now: string): OwnershipSubject {
    return observedLeaseCopy(subject, controllerLiveness(subject, this.liveness), now, this.leaseDurationMs, this.gracePeriodMs);
  }

  private isExpired(subject: OwnershipSubject, now: string): boolean {
    return leaseHasExpired(subject, controllerLiveness(subject, this.liveness), now, this.gracePeriodMs);
  }

  private authCode(
    subject: OwnershipSubject,
    controller: ControllerIdentity,
    token: string,
    leaseVersion: number | undefined,
    now: string,
  ): "OWNERSHIP_LOST" | "LEASE_TOKEN_INVALID" | "LEASE_EXPIRED" | undefined {
    if (this.isExpired(subject, now) || subject.lease.state === "orphaned") return "LEASE_EXPIRED";
    if (
      !isControlled(subject)
      || subject.lease.controller?.controllerId !== controller.controllerId
      || (leaseVersion !== undefined && subject.lease.version !== leaseVersion)
    ) {
      return "OWNERSHIP_LOST";
    }
    if (subject.lease.tokenHash === undefined || subject.lease.tokenHash !== hashToken(token)) {
      return "LEASE_TOKEN_INVALID";
    }
    return undefined;
  }

  private tokenFor(input: AuthenticatedLeaseInput, subjectId: string): string {
    return input.leaseTokens?.[subjectId] ?? input.leaseToken ?? "";
  }

  private renewed(subject: OwnershipSubject, now: string): OwnershipSubject {
    return {
      ...subject,
      lease: {
        ...subject.lease,
        state: "active",
        renewedAt: now,
        expiresAt: this.after(now, this.leaseDurationMs),
        contest: undefined,
      },
      updatedAt: now,
    };
  }

  private withNewController(
    subject: OwnershipSubject,
    controller: ControllerIdentity,
    now: string,
    code: "ACQUIRED" | "ALREADY_CONTROLLED" | "TRANSFERRED",
  ): { subject: OwnershipSubject; outcome: OwnershipOutcome } {
    const token = this.issueToken();
    const updated: OwnershipSubject = {
      ...subject,
      lease: {
        leaseId: subject.lease.leaseId,
        version: subject.lease.version + 1,
        state: "active",
        controller: ControllerIdentitySchema.parse(controller),
        tokenHash: hashToken(token),
        issuedAt: now,
        renewedAt: now,
        expiresAt: this.after(now, this.leaseDurationMs),
      },
      updatedAt: now,
    };
    return {
      subject: updated,
      outcome: {
        ...this.outcome(updated, code),
        leaseToken: token,
      },
    };
  }

  private contested(
    subject: OwnershipSubject,
    actor: ControllerIdentity,
    reason: string,
    now: string,
  ): { subject: OwnershipSubject; outcome: OwnershipOutcome } {
    const contested: OwnershipSubject = {
      ...subject,
      lease: {
        ...subject.lease,
        state: "contested",
        contest: { actor, contestedAt: now, reason },
      },
      updatedAt: now,
    };
    return {
      subject: contested,
      outcome: this.outcome(
        contested,
        "LEASE_CONFLICT",
        `controlled by ${contested.lease.controller?.controllerId ?? "unknown"} until ${contested.lease.expiresAt}`,
      ),
    };
  }

  private outcome(
    subject: OwnershipSubject,
    code: OwnershipOutcome["code"],
    message?: string,
  ): OwnershipOutcome {
    return {
      subjectId: subject.subjectId,
      code,
      leaseVersion: subject.lease.version,
      ...(subject.lease.controller === undefined
        ? {}
        : { currentController: subject.lease.controller }),
      leaseExpiresAt: subject.lease.expiresAt,
      ...(message === undefined ? {} : { message }),
    };
  }

  private result(
    mutationId: string,
    operation: OwnershipOperation,
    outcomes: OwnershipOutcome[],
  ): OwnershipMutationResult {
    return OwnershipMutationResultSchema.parse({
      mutationId,
      operation,
      idempotentReplay: false,
      outcomes,
    });
  }

  /**
   * A never-registered worker as an unowned subject, for {@link handoffBatch} alone.
   *
   * It is deliberately built without a controller. Handing it to one is {@link withNewController}'s
   * job and nothing else's, so a handed-off manual worker gets its lease through exactly the path
   * every other worker's lease comes through. Nothing observes this intermediate: it is never
   * persisted, and the subject reaches disk already owned.
   */
  private unownedSubject(
    subjectId: string,
    register: NonNullable<HandoffBatchMember["register"]>,
    now: string,
  ): OwnershipSubject {
    return OwnershipSubjectSchema.parse({
      schemaVersion: WORKER_COORDINATION_SCHEMA_VERSION,
      subjectId,
      subjectKind: "worker",
      origin: register.origin,
      lifecycle: register.lifecycle,
      resources: register.resources,
      lease: {
        leaseId: this.id(),
        version: 1,
        state: "orphaned",
        issuedAt: now,
        renewedAt: now,
        expiresAt: now,
        orphanedAt: now,
        reason: "registered by directed handoff",
      },
      decisionGate: { state: "none" },
      updatedAt: now,
    });
  }

  private handoffBatchResult(
    mutationId: string,
    committed: boolean,
    outcomes: OwnershipOutcome[],
    handoff?: WorkerHandoff,
  ): HandoffBatchResult {
    return {
      ...this.result(mutationId, "handoff", outcomes),
      committed,
      ...(handoff === undefined ? {} : { handoff }),
    };
  }

  private adoptBatchResult(
    mutationId: string,
    committed: boolean,
    outcomes: OwnershipOutcome[],
  ): AdoptBatchResult {
    return {
      ...this.result(mutationId, "adopt", outcomes),
      committed,
    };
  }

  private requireBudgetableSubject(subjectId: string): OwnershipSubject {
    const subject = this.requireSubject(subjectId);
    if (subject.subjectKind !== "worker") {
      throw new WorkerCoordinationError(
        "BUDGET_UNSUPPORTED_SUBJECT",
        `Subject ${subjectId} is not a worker`,
      );
    }
    return subject;
  }

  private requireBudget(subject: OwnershipSubject): WorkerBudgetRecord {
    if (subject.budget === undefined) {
      throw new WorkerCoordinationError(
        "BUDGET_NOT_DECLARED",
        `Subject ${subject.subjectId} has no scoped budget`,
      );
    }
    return subject.budget;
  }

  private assertBudgetRevision(budget: WorkerBudgetRecord, expectedRevision: number): void {
    if (budget.revision !== expectedRevision) {
      throw new WorkerCoordinationError(
        "BUDGET_REVISION_CONFLICT",
        `Budget revision ${budget.revision} does not match expected revision ${expectedRevision}`,
      );
    }
  }

  private budgetResult(
    mutationId: string,
    operation: WorkerBudgetMutationResult["operation"],
    subjectId: string,
    budget: WorkerBudgetRecord,
    changed: boolean,
  ): WorkerBudgetMutationResult {
    return WorkerBudgetMutationResultSchema.parse({
      mutationId,
      operation,
      subjectId,
      revision: budget.revision,
      changed,
      idempotentReplay: false,
      budget,
    });
  }

  private budgetAudit(
    input: { mutationId: string; reason: string },
    operation: WorkerBudgetMutationResult["operation"],
    subject: OwnershipSubject,
    outcome: string,
  ): OwnershipAuditRecord {
    return this.audit(
      input.mutationId,
      operation,
      subject,
      BROKER_ACTOR,
      input.reason,
      subject.lease.controller,
      subject.lease.controller,
      subject.lease.state,
      subject.lease.state,
      outcome,
    );
  }

  private async persistBudgetReceipt(
    result: WorkerBudgetMutationResult,
    requestHash: string,
    transaction: CoordinationTransaction,
  ): Promise<void> {
    await this.persistReceipt(
      result.mutationId,
      result.operation,
      result,
      transaction,
      requestHash,
    );
  }

  private replayBudget(
    mutationId: string,
    operation: WorkerBudgetMutationResult["operation"],
    requestHash: string,
  ): WorkerBudgetMutationResult | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, operation);
    if (receipt.requestHash !== requestHash) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${mutationId} already used for a different ${operation} request`,
      );
    }
    return {
      ...WorkerBudgetMutationResultSchema.parse(receipt.result),
      idempotentReplay: true,
    };
  }

  private replayRegistration(
    mutationId: string,
    requestHash: string,
  ): OwnershipMutationResult | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, "register");
    if (receipt.requestHash !== undefined && receipt.requestHash !== requestHash) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${mutationId} already used for a different register request`,
      );
    }
    return {
      ...OwnershipMutationResultSchema.parse(receipt.result),
      idempotentReplay: true,
    };
  }

  private notifyBudgetUpdate(subjectId: string, budget: WorkerBudgetRecord): void {
    for (const listener of this.budgetListeners) {
      try {
        listener(subjectId, budget);
      } catch {
        // Listener failure cannot roll back or misreport an already-fsynced budget mutation.
      }
    }
  }

  private audit(
    mutationId: string,
    operation: OwnershipOperation,
    subject: OwnershipSubject,
    actor: ControllerIdentity,
    reason: string,
    priorController: ControllerIdentity | undefined,
    newController: ControllerIdentity | undefined,
    priorLeaseState: OwnershipSubject["lease"]["state"] | undefined,
    newLeaseState: OwnershipSubject["lease"]["state"] | undefined,
    outcome: string,
  ): OwnershipAuditRecord {
    return {
      auditId: this.id(),
      mutationId,
      operation,
      subjectId: subject.subjectId,
      actor: ControllerIdentitySchema.parse(actor),
      occurredAt: this.now(),
      ...(priorController === undefined ? {} : { priorController }),
      ...(newController === undefined ? {} : { newController }),
      ...(priorLeaseState === undefined ? {} : { priorLeaseState }),
      ...(newLeaseState === undefined ? {} : { newLeaseState }),
      reason,
      outcome,
    };
  }

  private connectedObservation(
    controller: ControllerIdentity,
    observedAt: string,
    reason: string,
  ): ControllerLiveness {
    return heartbeatObservation(controller, this.liveness.get(controller.controllerId), observedAt, reason);
  }

  private async commitWithReceipt(
    result: OwnershipMutationResult,
    transaction: CoordinationTransaction,
  ): Promise<void> {
    await this.persistReceipt(result.mutationId, result.operation, result, transaction);
  }

  private async commitAck(
    mutationId: string,
    operation: "event-submit" | "event-resolve",
    ack: EventAck,
    transaction: CoordinationTransaction,
  ): Promise<void> {
    await this.persistReceipt(mutationId, operation, ack, transaction);
  }

  private async persistReceipt(
    mutationId: string,
    operation: OwnershipOperation,
    result: unknown,
    transaction: CoordinationTransaction,
    requestHash?: string,
  ): Promise<void> {
    const receipt: MutationReceipt = {
      mutationId,
      operation,
      recordedAt: this.now(),
      ...(requestHash === undefined ? {} : { requestHash }),
      result,
    };
    await this.commit({ ...transaction, receipts: [...(transaction.receipts ?? []), receipt] });
  }

  private async commit(transaction: CoordinationTransaction): Promise<void> {
    const write = this.publish(transaction);
    if (transaction.subjects?.length) this.publishing = {
      subjects: transaction.subjects, settled: write.catch(() => { this.evidenceUncertain = true; }),
    };
    try { await write; } finally { this.publishing = undefined; }
  }

  private async publish(transaction: CoordinationTransaction): Promise<void> {
    await this.options.store.append(transaction);
    for (const subject of transaction.subjects ?? []) this.recordSubject(subject);
    for (const event of transaction.events ?? []) this.recordEvent(event);
    for (const checkpoint of transaction.checkpoints ?? []) {
      this.checkpoints.set(checkpointKey(checkpoint.workerId, checkpoint.correlationId), checkpoint);
    }
    for (const audit of transaction.audits ?? []) this.audits.push(audit);
    for (const entry of transaction.liveness ?? []) this.liveness.set(entry.controller.controllerId, entry);
    for (const handoff of transaction.handoffs ?? []) {
      this.handoffs.set(handoff.handoffId, handoff);
    }
    for (const receipt of transaction.receipts ?? []) this.receipts.set(receipt.mutationId, receipt);
  }

  private recordSubject(subject: OwnershipSubject): void {
    const { subjectId, resources: { sessionId } } = subject;
    const previous = this.subjects.get(subjectId)?.resources.sessionId;
    this.subjects.set(subjectId, subject);
    if (previous === sessionId) return;
    if (previous) {
      this.subjectsBySession.get(previous)?.delete(subjectId);
      if (!this.subjectsBySession.get(previous)?.size) this.subjectsBySession.delete(previous);
    }
    if (!sessionId) return;
    const ids = this.subjectsBySession.get(sessionId) ?? new Set<string>();
    ids.add(subjectId);
    this.subjectsBySession.set(sessionId, ids);
  }

  private recordEvent(event: StoredWorkerEvent): void {
    const previous = this.events.get(event.eventId);
    this.events.set(event.eventId, event);
    if (previous !== undefined && previous.workerId !== event.workerId) {
      this.rebuildEventSummary(previous.workerId);
    }
    const summary = this.eventSummaries.get(event.workerId) ?? {
      unresolvedCount: 0,
      lastOrdinal: 0,
    };
    this.eventSummaries.set(event.workerId, {
      unresolvedCount: summary.unresolvedCount
        - (previous !== undefined && previous.workerId === event.workerId && isUnresolved(previous) ? 1 : 0)
        + (isUnresolved(event) ? 1 : 0),
      lastOrdinal: Math.max(summary.lastOrdinal, event.ordinal),
    });
  }

  private rebuildEventSummary(workerId: string): void {
    let unresolvedCount = 0;
    let lastOrdinal = 0;
    for (const event of this.events.values()) {
      if (event.workerId !== workerId) continue;
      if (isUnresolved(event)) unresolvedCount += 1;
      lastOrdinal = Math.max(lastOrdinal, event.ordinal);
    }
    this.eventSummaries.set(workerId, { unresolvedCount, lastOrdinal });
  }

  private async rejectEvent(
    mutationId: string,
    eventId: string,
    errorCode: string,
    message: string,
    sequence?: number,
    expectedSequence?: number,
    transaction: CoordinationTransaction = {},
    operation: "event-submit" | "event-resolve" = "event-submit",
  ): Promise<EventAck> {
    return this.recordAck(mutationId, operation, {
      code: "rejected",
      eventId,
      ...(sequence === undefined ? {} : { sequence }),
      ...(expectedSequence === undefined ? {} : { expectedSequence }),
      errorCode,
      message,
    }, transaction);
  }

  private async recordAck(
    mutationId: string,
    operation: "event-submit" | "event-resolve",
    ack: EventAck,
    transaction: CoordinationTransaction = {},
  ): Promise<EventAck> {
    await this.persistReceipt(mutationId, operation, ack, transaction);
    return EventAckSchema.parse(ack);
  }

  private replayOwnership(
    mutationId: string,
    operation: OwnershipOperation,
  ): OwnershipMutationResult | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, operation);
    const prior = OwnershipMutationResultSchema.parse(receipt.result);
    return { ...prior, idempotentReplay: true };
  }

  private replayAdoptBatch(mutationId: string): AdoptBatchResult | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, "adopt");
    if (
      typeof receipt.result !== "object"
      || receipt.result === null
      || !("committed" in receipt.result)
      || typeof receipt.result.committed !== "boolean"
    ) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${mutationId} already used for non-batch adopt`,
      );
    }
    return {
      ...OwnershipMutationResultSchema.parse(receipt.result),
      committed: receipt.result.committed,
      idempotentReplay: true,
    };
  }

  private replayHandoffBatch(
    mutationId: string,
    requestHash: string,
    legacyRequestHash: string,
  ): HandoffBatchResult | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, "handoff");
    // A receipt from before `name` left the key still answers the same request it committed.
    if (receipt.requestHash !== requestHash && receipt.requestHash !== legacyRequestHash) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${mutationId} already used for a different handoff request`,
      );
    }
    if (
      typeof receipt.result !== "object"
      || receipt.result === null
      || !("committed" in receipt.result)
      || typeof receipt.result.committed !== "boolean"
    ) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${mutationId} already used for a non-handoff mutation`,
      );
    }
    const handoff = "handoff" in receipt.result && receipt.result.handoff !== undefined
      ? WorkerHandoffSchema.parse(receipt.result.handoff)
      : undefined;
    return {
      ...OwnershipMutationResultSchema.parse(receipt.result),
      committed: receipt.result.committed,
      ...(handoff === undefined ? {} : { handoff }),
      idempotentReplay: true,
    };
  }

  private replayAck(mutationId: string, operation: "event-submit" | "event-resolve"): EventAck | undefined {
    const receipt = this.receipts.get(mutationId);
    if (receipt === undefined) return undefined;
    this.assertReceiptOperation(receipt, operation);
    return EventAckSchema.parse(receipt.result);
  }

  private assertReceiptOperation(receipt: MutationReceipt, operation: OwnershipOperation): void {
    if (receipt.operation !== operation) {
      throw new WorkerCoordinationError(
        "MUTATION_ID_COLLISION",
        `mutation ${receipt.mutationId} already used for ${receipt.operation}`,
      );
    }
  }

  private requireSubject(subjectId: string): OwnershipSubject {
    const subject = this.subjects.get(subjectId);
    if (subject === undefined) {
      throw new WorkerCoordinationError("SUBJECT_NOT_FOUND", `Subject ${subjectId} not found`);
    }
    return subject;
  }

  private rateCount(workerId: string, now: string): number {
    const floor = Date.parse(now) - this.eventRateWindowMs;
    return [...this.events.values()].filter(
      (event) => event.workerId === workerId && Date.parse(event.receivedAt) > floor,
    ).length;
  }

  private ordinal(): number {
    const value = this.nextOrdinal;
    this.nextOrdinal += 1;
    return value;
  }

  private id(): string {
    return this.options.idFactory?.() ?? randomUUID();
  }

  private issueToken(): string {
    return this.options.tokenFactory?.() ?? randomBytes(32).toString("base64url");
  }

  private now(): string {
    return this.options.now?.() ?? new Date().toISOString();
  }

  private after(timestamp: string, durationMs: number): string {
    return new Date(Date.parse(timestamp) + durationMs).toISOString();
  }

  private assertReady(): void {
    if (!this.initialized) throw new Error("Worker coordination service is not initialized");
  }

  private exclusive<T>(operation: () => Promise<T>): Promise<T> {
    const run = this.tail.then(operation, operation);
    this.tail = run.then(() => undefined, () => undefined);
    return run;
  }
}

function hashRegisterSubjectInput(input: RegisterSubjectInput): string {
  // Registration historically treats mutationId as its full idempotency key. Bind only newly
  // introduced budget intent so old retry callers may still reconstruct incidental origin fields.
  return hashBudgetRequest({
    subjectId: input.subjectId,
    budget: input.budget ?? null,
  });
}

function hashBudgetRequest(value: unknown): string {
  return createHash("sha256").update(canonicalJson(value)).digest("hex");
}

function observedBudgetEnforcement(
  budget: WorkerBudgetRecord,
  reachedAt: string,
): WorkerBudgetEnforcement {
  const threshold = workerBudgetThresholdEnforcement(budget, reachedAt);
  const current = budget.enforcement;
  if (current.state === "active") return threshold;
  if (
    threshold.state === "hard-reached"
    && (current.state === "soft-pending" || current.state === "soft-notified")
  ) {
    return threshold;
  }
  return current;
}

function enforcementReachedAt(enforcement: WorkerBudgetEnforcement): string {
  if ("reachedAt" in enforcement) return enforcement.reachedAt;
  throw new Error(`Budget enforcement state ${enforcement.state} has no threshold timestamp`);
}

function hashToken(token: string): string {
  return createHash("sha256").update(token).digest("hex");
}

function hashEvent(event: WorkerEvent): string {
  return createHash("sha256").update(JSON.stringify(event)).digest("hex");
}

function hashCheckpointRequest(input: {
  correlationId: string;
  workerId: string;
  requestedBy: ControllerIdentity;
  focus?: string | undefined;
  question?: string | undefined;
  mode: "non-blocking" | "decision-gate";
}): string {
  const controller = ControllerIdentitySchema.parse(input.requestedBy);
  return createHash("sha256").update(JSON.stringify({
    correlationId: input.correlationId,
    workerId: input.workerId,
    requestedBy: {
      controllerId: controller.controllerId,
      familyId: controller.familyId,
      scope: controller.scope,
    },
    focus: input.focus ?? null,
    question: input.question ?? null,
    mode: input.mode,
  })).digest("hex");
}

/**
 * The idempotency key for a handoff: the operator's request and nothing else.
 *
 * Members are hashed as bare subject ids. Everything else a member carries is broker-derived:
 * `register` is bootstrap material for a manual worker, and `name` is the session registry's own
 * mutable name, which a rename changes and a deregistration removes. Only the operator's request is
 * stable across a retry, so only the operator's request may key one — hashing broker state would
 * turn a lost response into MUTATION_ID_COLLISION instead of replaying the committed receipt. Both
 * still travel in the batch and reach the manifest; neither keys it.
 */
function hashHandoffRequest(input: HandoffBatchInput): string {
  return hashHandoffPayload(input, input.members.map(({ subjectId }) => subjectId));
}

/**
 * The member derivation this hash used before the review that removed `name` from it.
 *
 * Receipts written by that build are already on disk. An identical retry of one of them recomputes
 * the stable hash, which cannot match what was stored, so a committed handoff would answer
 * MUTATION_ID_COLLISION — the very failure removing `name` exists to prevent. A stored hash is
 * therefore accepted against either derivation, and every hash written from here on is the stable
 * one: this is read-side compatibility, not a second key.
 */
function legacyHashHandoffRequest(input: HandoffBatchInput): string {
  return hashHandoffPayload(
    input,
    input.members.map(({ subjectId, name }) => ({ subjectId, name: name ?? null })),
  );
}

function hashHandoffPayload(input: HandoffBatchInput, members: unknown): string {
  const actor = ControllerIdentitySchema.parse(input.actor);
  const recipient = ControllerIdentitySchema.parse(input.recipient);
  return createHash("sha256").update(canonicalJson({
    actor,
    recipient,
    recipientSessionId: input.recipientSessionId,
    directive: input.directive,
    members,
    reason: input.reason,
    handoffId: input.handoffId ?? null,
  })).digest("hex");
}

function canonicalJson(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(",")}]`;
  const object = value as Record<string, unknown>;
  return `{${Object.keys(object)
    .filter((key) => object[key] !== undefined)
    .sort()
    .map((key) => `${JSON.stringify(key)}:${canonicalJson(object[key])}`)
    .join(",")}}`;
}

function checkpointKey(workerId: string, correlationId: string): string {
  return `${workerId}\0${correlationId}`;
}

function isPinned(event: StoredWorkerEvent): boolean {
  return event.kind === "EXCEPTION"
    || event.kind === "DECISION_REQUEST"
    || event.interventionRequired;
}

function isUnresolved(event: StoredWorkerEvent): boolean {
  return isPinned(event) && event.state === "active";
}

function eventIdOf(value: unknown): string {
  if (
    typeof value === "object"
    && value !== null
    && "eventId" in value
    && typeof (value as { eventId?: unknown }).eventId === "string"
  ) {
    return (value as { eventId: string }).eventId.slice(0, 256) || "invalid-event";
  }
  return "invalid-event";
}

function authMessage(code: string, subject: OwnershipSubject): string {
  if (code === "LEASE_EXPIRED") {
    return `lease expired; worker ${subject.subjectId} is orphaned and adoptable`;
  }
  if (code === "LEASE_TOKEN_INVALID") return "lease token does not authenticate current controller";
  return `ownership lost to ${subject.lease.controller?.controllerId ?? "no controller"}; lease version ${subject.lease.version}`;
}

function mergeProgress(previous: StoredWorkerEvent, next: WorkerEvent): WorkerEvent {
  const evidenceRefs = [...new Set([...previous.evidenceRefs, ...next.evidenceRefs])]
    .slice(-WORKER_EVENT_LIMITS.evidenceRefs);
  const changedAssumptions = [
    ...new Set([...previous.changedAssumptions, ...next.changedAssumptions]),
  ].slice(-WORKER_EVENT_LIMITS.changedAssumptions);
  const structuredFacts = Object.fromEntries(
    Object.entries({
      ...(previous.structuredFacts ?? {}),
      ...(next.structuredFacts ?? {}),
    }).slice(-WORKER_EVENT_LIMITS.facts),
  );
  return WorkerEventSchema.parse({
    ...next,
    evidenceRefs,
    changedAssumptions,
    structuredFacts,
  });
}
