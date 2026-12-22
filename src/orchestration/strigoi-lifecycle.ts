import { randomUUID } from "node:crypto";
import { isAbsolute } from "node:path";
import { STRIGOI_KEY, StrigoiDesiredSchema, StrigoiSelectionSchema, type StrigoiDesired, type StrigoiIdentity, type StrigoiSelection, type StrigoiState } from "../domain/strigoi.js";
import type { SessionRecord } from "../domain/session.js";
import type { OrchestratorBindingRepository } from "./persistence-ports.js";
import type { OrchestratorManager } from "./orchestrator-manager.js";
import { orchestratorLaunchBinding } from "./orchestrator-launch-policy.js";
import type { LaunchReservation, SessionLookupPort, SessionStartPort, SessionLaunchOutcomePort } from "./session/session-ports.js";
import type { StrigoiAdmissionPort, StrigoiInspection, StrigoiRepository } from "./strigoi-ports.js";
import { loadStrigoiPrompt, type StrigoiPromptOptions } from "./strigoi-prompt.js";
import { legacyRetirementMatches } from "../domain/strigoi-legacy-retirement.js";
import { StrigoiSuccessionRetry, storageFailure, type SuccessionWait } from "./strigoi-succession-retry.js";

const RETRY_DELAYS = [1000, 5000, 30000] as const;
const errorCode = (error: unknown): string => typeof error === "object" && error !== null && "code" in error ? String(error.code) : "LAUNCH_FAILED";
const permanent = (code: string): boolean => /AUTH|CREDENTIAL|LOGIN|PERMISSION|APPROVAL|UNSUPPORTED|NOT_REGISTERED|INVALID|ENOENT|EACCES|CONFIG|SELECTION/.test(code);
function launchFailureCode(error: unknown, depth = 0): string {
  const code = errorCode(error);
  if (permanent(code)) return code;
  if (error instanceof Error && error.name === "ZodError") return "STRIGOI_INVALID_CONFIGURATION";
  // Provider preparation can wrap filesystem/auth errors (notably Codex Remote Control).
  if (error instanceof Error && depth < 4 && error.cause !== undefined) {
    const cause = launchFailureCode(error.cause, depth + 1);
    if (permanent(cause)) return cause;
  }
  return code;
}
export const strigoiLaunchFailureIsPermanent = (error: unknown): boolean => permanent(launchFailureCode(error));
const identity = (state: StrigoiState): StrigoiIdentity | undefined => state.activeBinding === undefined ? undefined
  : { sessionId: state.activeBinding.sessionId, incarnation: state.incarnation, generation: state.activeGeneration! };
const failure = (code: string): Error => Object.assign(new Error(code), { code });

export interface StrigoiLifecycleOptions extends StrigoiPromptOptions {
  repository: StrigoiRepository;
  bindings: OrchestratorBindingRepository;
  admission: StrigoiAdmissionPort;
  manager: Pick<OrchestratorManager, "prepareResident" | "observeResident">;
  registry: SessionLookupPort & SessionStartPort & SessionLaunchOutcomePort & {
    ownsProcess(sessionId: string): boolean;
    stopResidentProcess(sessionId: string): Promise<void>;
    residentRetirement?(sessionId: string, generation: number): Promise<"confirmed" | "unknown">;
    workerTruth(sessionId: string): { modalOpen: boolean };
  };
  verifyContinuity?: () => Promise<void>;
}

/** Passive initial residence and desired-state fencing, with an injected succession driver. */
export class StrigoiLifecycle {
  private disposed = false;
  private epoch = 0;
  private wakeVersion = 0;
  private pending: Promise<void> | undefined;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private succession?: { recover(state: StrigoiState): Promise<void> };
  private now = () => Date.now();
  readonly retry: StrigoiSuccessionRetry;
  constructor(private readonly options: StrigoiLifecycleOptions) {
    this.retry = new StrigoiSuccessionRetry(options, () => this.now(), due => this.wakeSuccession(due));
  }
  attachSuccession(succession: { recover(state: StrigoiState): Promise<void> }, now?: () => number): void {
    this.succession = succession;
    if (now) this.now = now;
  }
  successionEpoch(): number { return this.epoch; }
  permitsSuccession(epoch: number): boolean { return !this.disposed && epoch === this.epoch; }
  async retirement(sessionId: string, generation: number): Promise<"confirmed" | "unknown"> {
    if (await this.options.registry.residentRetirement?.(sessionId, generation) === "confirmed") return "confirmed";
    if (this.options.registry.ownsProcess(sessionId)) return "unknown";
    const record = this.options.registry.get(sessionId), state = await this.options.repository.read();
    return record.generation === generation && state.legacyRetirements?.some(receipt => legacyRetirementMatches(receipt, record))
      ? "confirmed" : "unknown";
  }
  wakeSuccession(due: number): void {
    if (this.disposed) return;
    if (due <= this.now()) {
      if (!this.retry.signal()) return;
      this.wakeVersion++;
    }
    this.schedule(due);
  }

  /** Schedule against the latest phase, including mutations published by a yielding step. */
  async driveSuccession(drive: (epoch: number) => Promise<SuccessionWait | "idle">): Promise<StrigoiInspection> {
    const epoch = this.epoch, wakeVersion = this.wakeVersion;
    try {
      const result = await drive(epoch);
      const state = await this.options.repository.read();
      if (this.permitsSuccession(epoch)) {
        if (result === "idle") this.retry.reset();
        else this.retry.wait(state, epoch, result, wakeVersion !== this.wakeVersion);
      }
      return this.inspection(state);
    } catch (error) {
      if (errorCode(error) === "STRIGOI_STALE_TRANSITION") throw error;
      // The failed effect may have published a new phase. Preserve the original failure
      // even if the journal itself is unreadable, and never acknowledge a failed write.
      const state = await this.options.repository.read().catch(() => undefined);
      if (this.permitsSuccession(epoch)) {
        if (state) this.retry.observe(state, epoch);
        if (wakeVersion === this.wakeVersion || storageFailure(error)) this.retry.failed(error, state);
      }
      throw error;
    }
  }

  /** Core boot calls this before exposing the socket; no provider work is performed here. */
  async quiesce(): Promise<void> { await this.freeze(await this.options.repository.read()); }

  async configure(selection: StrigoiSelection, mutationId: string): Promise<StrigoiInspection> {
    const parsed = StrigoiSelectionSchema.parse(selection);
    await this.options.verifyContinuity?.();
    if (!isAbsolute(parsed.cwd)) throw failure("INVALID_SESSION_CWD");
    await this.authority(async () => {
      const state = await this.options.repository.read();
      if (JSON.stringify(state.selection) === JSON.stringify(parsed)) return;
      if (state.activeBinding || state.transition?.successor) {
        // Model and effort are what renewal relaunches with, so changing them leaves the running
        // incarnation alone and takes effect at the next renewal. Provider and cwd stay fixed.
        if (state.selection?.provider !== parsed.provider || state.selection.cwd !== parsed.cwd) throw failure("STRIGOI_CONFIGURATION_IN_USE");
        await this.write(state, { selection: parsed }, mutationId);
        return;
      }
      await this.write(state, { selection: parsed, desired: "enabled", hold: undefined, transition: undefined }, mutationId);
    });
    return this.inspect();
  }

  async setDesired(desired: StrigoiDesired, mutationId: string, expectedSessionId?: string): Promise<void> {
    StrigoiDesiredSchema.parse(desired);
    // Synchronous fence catches preparation/initialization that resolves while freeze drains.
    this.epoch += 1;
    this.clearTimer();
    this.retry.reset();
    const validateTarget = (state: StrigoiState) => {
      if (expectedSessionId && state.activeBinding?.sessionId !== expectedSessionId && state.transition?.successor?.sessionId !== expectedSessionId) {
        this.wakeSuccession(this.now()); throw failure("STRIGOI_STALE_INCARNATION");
      }
    };
    const initial = await this.options.repository.read(); validateTarget(initial);
    await this.freeze(initial);
    if (desired === "enabled") await this.options.verifyContinuity?.();
    const state = await this.authority(async () => {
      const current = await this.options.repository.read();
      validateTarget(current);
      if (desired === "enabled" && !current.selection) throw failure("STRIGOI_NOT_CONFIGURED");
      if (current.desired === desired && (desired !== "enabled" || !current.hold)) return current;
      // An unresolved assigned identity must survive resume; clearing it would authorize duplicates.
      let transition = current.transition?.predecessor || current.transition?.successor ? current.transition : undefined;
      if (desired === "enabled" && transition) transition = { ...transition, recoveryAttempts: 0 };
      if (desired === "enabled" && transition?.predecessor && transition.phase === "launching" && !transition.successor)
        transition = { ...transition, attempts: 0, recoveryAttempts: 0, nextAttemptAt: undefined, launchStartedAt: undefined };
      return this.write(current, { desired, ...(desired === "enabled" ? { hold: undefined, transition } : {}) }, mutationId);
    });
    if (desired !== "enabled") await this.stopOwned(state);
  }

  reconcile(): Promise<void> {
    if (this.disposed) return Promise.resolve();
    if (this.pending) { this.reconcileAgain = true; return this.pending; }
    const work = async () => {
      do {
        this.reconcileAgain = false;
        if (this.retry.storageBlocked()) return;
        const epoch = this.epoch;
        try {
          await this.reconcileOnce();
          this.retry.reconciled();
        }
        catch (error) {
          if (!this.succession || !storageFailure(error)) throw error;
          if (this.permitsSuccession(epoch) && !this.retry.storageBlocked()) this.retry.failed(error);
        }
      } while (this.reconcileAgain && !this.disposed);
    };
    this.pending = work().finally(() => {
      this.pending = undefined;
      if (this.reconcileAgain && !this.disposed && !this.timer) this.schedule(this.now());
    });
    return this.pending;
  }
  private reconcileAgain = false;

  async inspect(): Promise<StrigoiInspection> {
    return this.inspection(await this.options.repository.read());
  }

  private inspection(snapshot: StrigoiState): StrigoiInspection {
    const state = this.retry.inspect(snapshot);
    const id = state.activeBinding?.sessionId ?? state.transition?.successor?.sessionId;
    let runtime: SessionRecord | undefined;
    if (id) { try { runtime = this.options.registry.get(id); } catch { /* Missing is not proof of death. */ } }
    const ready = runtime?.executionState === "active" && runtime.exitCode === null && runtime.generation === state.activeGeneration
      && id !== undefined && this.owned(id) && !this.options.registry.workerTruth(id).modalOpen;
    const adopted = state.continuityReceipts?.some((r) => r.adoption !== undefined && r.adoption.identity.sessionId === id
      && r.adoption.identity.generation === state.activeGeneration && r.packet.sha256 === state.transition?.packet?.sha256) === true;
    // Review can be acknowledged before the deferred succession permits mutations.
    const transitioning = state.transition && !["complete", "aborted"].includes(state.transition.phase)
      && (!state.transition.adoptionDeferred || adopted);
    return { state, ...(runtime ? { runtime } : {}), ownership: id ? this.owned(id) ? "owned" : "unknown" : "none",
      readiness: state.hold || transitioning || state.desired !== "enabled" || !state.activeBinding || !ready ? state.selection ? "held" : "unconfigured" : adopted ? "ready" : "passive",
      adoption: adopted ? "acknowledged" : state.latestPacket || state.incarnation > 1 ? "pending" : "not-required", usage: "unknown" };
  }

  dispose(): void {
    this.disposed = true; this.epoch += 1; this.clearTimer();
    void this.quiesce().catch((error: unknown) => this.options.onError?.(error));
  }

  /** Registry-only hooks. Public start schemas cannot supply a launch reservation. */
  async validateReservation(reservation: LaunchReservation): Promise<void> {
    const state = await this.options.repository.read();
    if (this.disposed || state.desired !== "enabled" || state.transition?.id !== reservation.transitionId
      || state.transition.phase !== "launching" || state.transition.successor?.sessionId !== reservation.sessionId
      || (state.activeBinding !== undefined && (!state.transition.retirementConfirmedAt
        || state.transition.predecessor?.sessionId !== state.activeBinding.sessionId)) || state.hold) throw failure("STRIGOI_RESERVATION_UNAUTHORIZED");
  }

  async beforeStop(sessionId: string): Promise<void> {
    const state = await this.options.repository.read().catch((error: unknown) => {
      if (errorCode(error) === "STRIGOI_CORRUPT_STATE") return undefined;
      throw error;
    });
    if (!state) return; // Corruption already disables launches; unrelated stop remains available.
    if ((state.activeBinding?.sessionId === sessionId || state.transition?.successor?.sessionId === sessionId) && state.desired === "enabled") {
      await this.setDesired("suspended", `stop:${randomUUID()}`, sessionId);
    }
  }

  async beforeResume(sessionId: string): Promise<void> {
    if (this.options.registry.get(sessionId).kind !== "orchestrator") return;
    const binding = await this.options.bindings.findBySessionId(sessionId);
    if (binding !== undefined && binding.kind !== "resident") return;
    // Unbound ordinary workers have no resident lifecycle. Corruption must not strand them.
    if ((await this.options.repository.retentionPins()).has(sessionId)) throw Object.assign(new Error("STRIGOI_RESUME_REQUIRES_LIFECYCLE: use cyberdeck strigoi resume; retained incarnations cannot resume in place"), { code: "STRIGOI_RESUME_REQUIRES_LIFECYCLE" });
  }

  /** Shared runtime fencing after ordinary reconciliation or a drained terminal transition. */
  async reconcileActive(epoch: number): Promise<void> {
    let state = await this.options.repository.read();
    if (!state.activeBinding || state.desired !== "enabled" || !this.permitsSuccession(epoch)
      || state.transition && !["complete", "aborted"].includes(state.transition.phase)) return;
    if (!this.owned(state.activeBinding.sessionId)) { await this.freeze(state); await this.hold("launch-ownership-unresolved", "Recorded identity has no owned runtime; the succession recovery collaborator is not wired."); return; }
    const record = this.options.registry.get(state.activeBinding.sessionId);
    if (record.generation !== state.activeGeneration) { await this.freeze(state); await this.hold("launch-ownership-unresolved", "Runtime generation differs from the active binding."); return; }
    if (record.executionState !== "active" || record.exitCode !== null) { await this.freeze(state); await this.hold("provider-unavailable", "The owned runtime is not active; inspect provider evidence before recovery."); return; }
    if (this.options.registry.workerTruth(record.id).modalOpen) { await this.freeze(state); await this.hold("provider-permission-modal", "Provider requires operator input; no automatic answer or model turn."); return; }
    if (state.hold?.code === "provider-permission-modal") {
      state = await this.authority(async () => {
        const current = await this.options.repository.read();
        return current.hold?.code === "provider-permission-modal" ? this.write(current, { hold: undefined }) : current;
      });
    }
    if (!state.hold && state.desired === "enabled" && this.permitsSuccession(epoch)) await this.options.admission.reopen(identity(state)!);
  }

  private async reconcileOnce(): Promise<void> {
    const epoch = this.epoch;
    let state = await this.options.repository.read();
    if (this.disposed) return;
    if (state.hold?.code === "continuity-evidence-unavailable") { await this.freeze(state); return; }
    if (this.succession && (state.transition?.predecessor
      || state.activeBinding && (!this.owned(state.activeBinding.sessionId)
        || this.options.registry.get(state.activeBinding.sessionId).exitCode !== null))) {
      if (!this.retry.blocked(state, epoch)) await this.succession.recover(state);
      return;
    }
    if (!state.activeBinding && state.transition?.successor) {
      await this.resolveAssigned(state, epoch); return;
    }
    if (state.desired !== "enabled") return;
    if (state.activeBinding) {
      await this.reconcileActive(epoch); return;
    }
    if (state.hold) return;
    if (state.transition?.nextAttemptAt && Date.parse(state.transition.nextAttemptAt) > this.now()) {
      this.schedule(Date.parse(state.transition.nextAttemptAt)); return;
    }
    if ((state.transition?.attempts ?? 0) >= RETRY_DELAYS.length) {
      await this.hold("launch-retries-exhausted", "Three passive launch attempts failed; explicit resume starts a new episode."); return;
    }
    if (state.incarnation > 0) { await this.hold("continuity-required", "A previous incarnation requires the succession facility."); return; }
    await this.freeze(state); // Always outside the canonical authority transaction.
    let reservedHere = false;
    state = await this.authority(async () => {
      const current = await this.options.repository.read();
      if (this.disposed || epoch !== this.epoch || current.desired !== "enabled" || current.activeBinding || current.transition?.successor) return current;
      const successor = { sessionId: randomUUID(), incarnation: current.incarnation + 1, generation: 1 };
      const reserved = await this.write(current, { transition: { id: current.transition?.id ?? randomUUID(), expectedIncarnation: current.incarnation,
        reason: "passive-start", phase: "launching", attempts: (current.transition?.attempts ?? 0) + 1, successor },
        retainedSessionIds: [...current.retainedSessionIds, successor.sessionId] });
      reservedHere = true;
      return reserved;
    });
    if (!reservedHere) return;
    if (this.disposed || epoch !== this.epoch || state.desired !== "enabled") {
      await this.settleFailure(state, failure("STRIGOI_LAUNCH_CANCELLED")); return;
    }
    await this.launch(state, epoch);
  }

  private async launch(reserved: StrigoiState, epoch: number): Promise<void> {
    const transition = reserved.transition!, successor = transition.successor!;
    let registryEntered = false;
    try {
      const { request } = await this.options.manager.prepareResident(reserved.selection!);
      request.providerInstructions += `\n\n${await loadStrigoiPrompt(reserved, this.options)}`;
      if (this.disposed || epoch !== this.epoch) throw failure("STRIGOI_LAUNCH_CANCELLED");
      registryEntered = true;
      await this.options.registry.start(request, undefined, async (record) => {
        const current = await this.options.repository.read();
        await this.write(current, { transition: { ...current.transition!, successor: { ...successor, generation: record.generation! } } });
      }, undefined, async (apply) => this.authority(async () => {
        if (this.disposed || this.epoch !== epoch) throw failure("STRIGOI_LAUNCH_CANCELLED");
        await this.validateReservation({ sessionId: successor.sessionId, transitionId: transition.id });
        return apply();
      }), { sessionId: successor.sessionId, transitionId: transition.id });
    } catch (error) {
      // Manager preparation precedes the registry entirely. Once start is entered only the
      // coordinator's execution evidence can prove failure, irrespective of activation callbacks.
      if (!registryEntered) { await this.settleFailure(reserved, error); return; }
    }
    await this.resolveAssigned(await this.options.repository.read(), epoch);
  }

  private async resolveAssigned(state: StrigoiState, epoch: number): Promise<void> {
    const transition = state.transition, successor = transition?.successor;
    if (!successor || !transition || state.activeBinding) return;
    const reservation = { sessionId: successor.sessionId, transitionId: transition.id };
    const outcome = this.options.registry.launchOutcome(reservation, successor.generation);
    if (outcome.kind === "failed") { await this.settleFailure(state, outcome.error); return; }
    if (outcome.kind === "unresolved" && await this.options.registry.residentRetirement?.(successor.sessionId, successor.generation) === "confirmed") {
      await this.settleFailure(state, failure("STRIGOI_RESERVED_RUNTIME_RETIRED")); return;
    }
    if (outcome.kind !== "owned") {
      await this.hold("launch-ownership-unresolved", "Launch outcome has no matching owned execution or proven failure; do not start another process."); return;
    }
    if (this.disposed || epoch !== this.epoch || state.desired !== "enabled") {
      await this.stopOwned(state);
      const stopped = this.options.registry.launchOutcome(reservation, successor.generation);
      if (stopped.kind === "failed") await this.settleFailure(state, stopped.error);
      return;
    }
    // Drain outside authority, then recheck native ownership/generation inside the activation CAS.
    await this.options.admission.freeze(successor);
    const activation = await this.authority(async () => {
      const current = await this.options.repository.read();
      if (current.activeBinding || current.transition?.id !== transition.id
        || current.transition.successor?.sessionId !== successor.sessionId) return undefined;
      const fresh = this.options.registry.launchOutcome(reservation, successor.generation);
      // Preserve terminal evidence even when suspension/disposal fenced activation while queued.
      // Settlement takes authority separately; never nest it or depend on a coalesced exit notice.
      if (fresh.kind === "failed") return fresh;
      if (fresh.kind !== "owned" || this.disposed || epoch !== this.epoch || current.desired !== "enabled") return undefined;
      const session = fresh.session;
      const binding = { ...orchestratorLaunchBinding(session, { kind: "fleet" }, session, STRIGOI_KEY, "resident"), resident: { name: "strigoi" as const, incarnation: successor.incarnation } };
      const modal = this.options.registry.workerTruth(session.id).modalOpen;
      return { kind: "committed" as const, state: await this.write(current, { activeBinding: binding, activeGeneration: session.generation!, incarnation: successor.incarnation,
        transition: { ...current.transition, phase: "complete", successor },
        hold: modal ? { code: "provider-permission-modal", detail: "Provider requires operator input; no automatic answer or model turn.", sourceIds: [session.id] } : undefined }) };
    });
    if (activation?.kind === "failed") { await this.settleFailure(state, activation.error); return; }
    if (!activation) { if (this.disposed || epoch !== this.epoch) await this.stopOwned(await this.options.repository.read()); return; }
    const committed = activation.state;
    await this.options.manager.observeResident(committed.activeBinding!, outcome.session);
    if (!committed.hold && !this.disposed && epoch === this.epoch) await this.options.admission.reopen(successor);
  }

  private async settleFailure(reserved: StrigoiState, error: unknown): Promise<void> {
    const transition = reserved.transition!, successor = transition.successor!;
    await this.authority(async () => {
      const current = await this.options.repository.read();
      if (current.activeBinding || current.transition?.id !== transition.id || current.transition.successor?.sessionId !== successor.sessionId) return;
      const code = launchFailureCode(error), detail = error instanceof Error ? error.message : String(error);
      const due = this.now() + RETRY_DELAYS[transition.attempts - 1]!;
      // Settle even while suspended/disposed: desired state is preserved, and resume may safely
      // reset this episode. Retention pins remain; a settled identity is never reused.
      await this.write(current, { transition: { ...current.transition, successor: undefined, phase: "requested",
        nextAttemptAt: permanent(code) ? undefined : new Date(due).toISOString() },
        hold: permanent(code) ? { code, detail, sourceIds: [successor.sessionId] } : undefined });
      if (!permanent(code) && current.desired === "enabled") this.schedule(due);
    });
  }

  private authority<T>(apply: () => Promise<T>): Promise<T> {
    if (!this.options.bindings.withAuthority) throw failure("AUTHORITY_UNAVAILABLE");
    return this.options.bindings.withAuthority(apply);
  }
  private write(state: StrigoiState, patch: Partial<StrigoiState>, mutationId: string = randomUUID()): Promise<StrigoiState> {
    return this.options.repository.compareAndSwap(state.revision, mutationId, { ...state, ...patch, revision: state.revision + 1, updatedAt: new Date().toISOString() });
  }
  private async freeze(state: StrigoiState): Promise<void> {
    const active = identity(state);
    if (active) await this.options.admission.freeze(active);
    if (state.transition?.successor) await this.options.admission.freeze(state.transition.successor);
  }
  private owned(id: string): boolean { try { return this.options.registry.ownsProcess(id); } catch { return false; } }
  private async stopOwned(state: StrigoiState): Promise<void> {
    for (const target of [identity(state), state.transition?.successor]) {
      if (target && this.owned(target.sessionId) && this.options.registry.get(target.sessionId).generation === target.generation) {
        await this.options.registry.stopResidentProcess(target.sessionId);
      }
    }
  }
  private async hold(code: string, detail: string): Promise<void> {
    await this.authority(async () => {
      const current = await this.options.repository.read();
      if (current.desired === "enabled" && current.hold?.code !== code) await this.write(current, { hold: { code, detail, sourceIds: [] } });
    });
  }
  private clearTimer(): void { if (this.timer) clearTimeout(this.timer); this.timer = undefined; }
  private schedule(due: number): void {
    this.clearTimer();
    if (this.disposed) return;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      if (this.now() < due) { this.schedule(due); return; }
      void this.reconcile().catch((e: unknown) => this.options.onError?.(e));
    }, Math.max(0, due - this.now()));
    this.timer.unref?.();
  }
}
