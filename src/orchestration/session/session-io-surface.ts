import { WakeHeldError, type WakeHoldReason, type InstructionAdmission } from "../../domain/instruction.js";
import type { ModalAnswerAttempt } from "../../domain/modal-descriptor.js";
import { SessionCatalog } from "./session-catalog.js";
import type { InstructionDelivery } from "./session-ports.js";
import {
  RegistryError,
  InstructionRefusedError,
  type AttachmentMode,
  type ExitSink,
  type FailureSink,
  type OutputSink,
  type RuntimeSession,
} from "./session-registry-ports.js";
import {
  requireInteractiveInput,
  requireSessionRuntime,
  requireTerminalFinalizationComplete,
  updateAttachmentState,
} from "./session-runtime-guards.js";
import { SessionUpdateBus } from "./session-update-bus.js";
import { guardUnattended, waitForUnattended } from "./unattended-input.js";

/** Operator inactivity tuning knob. Correctness also requires idle turn and empty composer. */
export const WAKE_OPERATOR_QUIET_MS = 3_000;

export interface SessionIoSurfaceOptions {
  catalog: SessionCatalog;
  bus: SessionUpdateBus;
}

/**
 * Every way a client reaches a running session, and every refusal that guards them.
 *
 * Attaching, typing, submitting a message, queueing an instruction, and resizing are one surface
 * because they share one set of preconditions — an active record, a settled terminal finalization,
 * an interactive input surface, and the client that actually holds control. Splitting them apart is
 * how a caller ends up with an input path that skips a check the others make.
 */
export class SessionIoSurface {
  private readonly catalog: SessionCatalog;
  private readonly bus: SessionUpdateBus;
  private readonly lastOperatorInput = new WeakMap<RuntimeSession, number>();
  private readonly humanSubmissions = new WeakMap<RuntimeSession, number>();
  private readonly heldWakes = new Map<string, WakeHoldReason>();
  private readonly quietTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private readonly startedAt: number;

  private now(): number { return this.catalog.options.now?.() ?? Date.now(); }

  constructor(options: SessionIoSurfaceOptions) {
    this.catalog = options.catalog;
    this.bus = options.bus;
    // After restart, old operator input times are unknown. Wait one window conservatively.
    this.startedAt = this.now();
    this.bus.onSessionUpdate((sessionId) => {
      const previous = this.heldWakes.get(sessionId);
      if (previous === undefined) return;
      const runtime = this.catalog.sessions.get(sessionId);
      if (runtime === undefined || runtime.record.executionState !== "active"
        || this.wakeHold(runtime) !== previous) {
        this.clearWakeHold(sessionId);
        this.bus.notifyDeliveryBoundary(sessionId);
      }
    });
  }

  async attach(
    sessionId: string,
    clientId: string,
    mode: AttachmentMode,
    output: OutputSink,
    ended: ExitSink = () => {},
    failed: FailureSink = () => {},
  ): Promise<Buffer> {
    const runtime = this.catalog.requireRuntime(sessionId);
    requireTerminalFinalizationComplete(runtime);
    if (runtime.record.executionState !== "active") {
      throw new RegistryError("SESSION_NOT_ACTIVE", "Session is not active; resume it before attaching");
    }
    const sessionRuntime = requireSessionRuntime(runtime);
    if (mode === "control") {
      if (runtime.controller !== undefined && runtime.controller.clientId !== clientId) {
        throw new RegistryError("SESSION_ALREADY_CONTROLLED", "Session already has a controller");
      }
      runtime.controller = { clientId, output, ended, failed };
      runtime.watchers.delete(clientId);
    } else {
      runtime.watchers.set(clientId, { output, ended, failed });
    }
    updateAttachmentState(runtime);
    try {
      // The sink is live. Snapshot before the journal can yield to another output callback.
      const replay = sessionRuntime.snapshot();
      await this.catalog.appendEvent("session.attached", sessionId, { clientId, mode });
      return replay;
    } catch (error) {
      if (runtime.controller?.clientId === clientId) delete runtime.controller;
      runtime.watchers.delete(clientId);
      updateAttachmentState(runtime);
      throw error;
    }
  }

  async detach(sessionId: string, clientId: string): Promise<void> {
    const runtime = this.catalog.requireRuntime(sessionId);
    let detached = false;
    let controllerReleased = false;
    if (runtime.controller?.clientId === clientId) {
      delete runtime.controller;
      detached = true;
      controllerReleased = true;
    }
    if (runtime.watchers.delete(clientId)) {
      detached = true;
    }
    if (!detached) return;
    updateAttachmentState(runtime);
    await this.catalog.appendEvent("session.detached", sessionId, { clientId });
    if (controllerReleased) this.bus.notifyControllerReleased(sessionId);
  }

  async releaseClient(clientId: string): Promise<void> {
    for (const sessionId of this.catalog.sessions.keys()) {
      await this.detach(sessionId, clientId);
    }
  }

  async write(sessionId: string, clientId: string | undefined, data: Buffer): Promise<void> {
    const runtime = this.catalog.requireRuntime(sessionId);
    this.catalog.assertMayConsume(sessionId);
    requireTerminalFinalizationComplete(runtime);
    if (runtime.record.executionState !== "active") {
      throw new RegistryError("SESSION_NOT_ACTIVE", "Session is not active");
    }
    requireInteractiveInput(runtime);
    if (runtime.controller !== undefined && runtime.controller.clientId !== clientId) {
      throw new RegistryError("NOT_SESSION_CONTROLLER", "Another client controls this session");
    }
    // Focus reports are terminal notifications, not an operator command. Still forward their
    // exact bytes, without invalidating native readiness or extending the operator quiet window.
    const focusReport = data.length === 3 && data[0] === 0x1b && data[1] === 0x5b
      && (data[2] === 0x49 || data[2] === 0x4f);
    // Record admitted controller bytes synchronously, before the PTY can echo them.
    if (data.length > 0 && !focusReport && runtime.controller?.clientId === clientId && clientId !== undefined) {
      this.lastOperatorInput.set(runtime, this.now());
    }
    if (data.length > 0 && !focusReport) runtime.turns.noteHumanInput(data);
    requireSessionRuntime(runtime).write(data);
    await this.catalog.appendEvent("session.input", sessionId, { bytes: data.length });
  }

  async submit(sessionId: string, clientId: string | undefined, message: string, expectedGeneration?: number): Promise<void> {
    this.catalog.assertMayConsume(sessionId);
    const runtime = this.catalog.requireRuntime(sessionId);
    requireTerminalFinalizationComplete(runtime);
    requireInteractiveInput(runtime);
    if (runtime.controller !== undefined && runtime.controller.clientId !== clientId) {
      throw new RegistryError("NOT_SESSION_CONTROLLER", "Another client controls this session");
    }
    const guard = expectedGeneration === undefined ? undefined : guardUnattended(
      runtime, expectedGeneration, () => this.catalog.requireRuntime(sessionId),
    );
    if (guard) {
      await waitForUnattended(runtime, () => guard() && !this.humanSubmissions.has(runtime));
      this.catalog.assertMayConsume(sessionId);
      if (!guard() || this.humanSubmissions.has(runtime)) throw new RegistryError("SESSION_BUSY", "Input boundary changed");
    }
    const adapter = this.catalog.requireAdapter(runtime.record.provider);
    const data = adapter.submitInput?.(message, runtime.record) ?? Buffer.from(`${message}\n`);
    // Human submit persists its prompt before writing. Reserve that in-flight input synchronously
    // so a wake cannot use its empty composer while the persistence await is outstanding.
    this.humanSubmissions.set(runtime, (this.humanSubmissions.get(runtime) ?? 0) + 1);
    try {
      runtime.turns.resetStallObservation();
      await this.catalog.appendTranscript(sessionId, "prompt", "human", message, {});
      delete runtime.record.attentionState;
      runtime.record.meaningfulUpdatedAt = new Date().toISOString();
      await this.catalog.persist(runtime);
      if (guard && !guard()) throw new RegistryError("SESSION_BUSY", "The provider input field is not ready");
      await this.write(sessionId, clientId, data);
    } finally {
      const remaining = (this.humanSubmissions.get(runtime) ?? 1) - 1;
      if (remaining === 0) this.humanSubmissions.delete(runtime);
      else this.humanSubmissions.set(runtime, remaining);
      if (this.heldWakes.has(sessionId)) this.bus.notifyDeliveryBoundary(sessionId);
    }
  }

  /**
   * Put one instruction in front of a worker, and report only what actually happened.
   *
   * The old contract wrote the payload to the runtime unconditionally and let the caller record
   * `delivered`. Bytes written at a terminal are not delivery: a worker sitting at a permission
   * modal is not reading its composer, so the entire instruction stayed there unsent while the
   * orchestrator had been told it landed, and the worker's next turn — a stale one — settled the
   * wait that was asking about it.
   *
   * Two rules replace that. The payload is never written at an unsafe boundary, so nothing lands in
   * a composer nobody is going to submit; and the strongest state this call can return is
   * `rendered`, because submission is something the broker observes afterwards rather than something
   * it may assume.
   */
  async submitInstruction(
    sessionId: string,
    message: string,
    source: "orchestrator" | "worker" | "broker" = "orchestrator",
    metadata: Record<string, unknown> = {},
    instructionId?: string,
    admission?: InstructionAdmission,
  ): Promise<InstructionDelivery> {
    this.catalog.assertMayConsume(sessionId);
    const runtime = this.catalog.requireRuntime(sessionId);
    const wake = source === "broker" && metadata.brokerOwned === true
      && metadata.submissionKind === "wake" && metadata.actorSessionId === sessionId
      && runtime.record.kind === "orchestrator";
    if (!wake && runtime.record.executionState === "active" && runtime.controller !== undefined) {
      throw new InstructionRefusedError();
    }
    if (runtime.record.executionState === "active") {
      requireInteractiveInput(runtime);
      if (wake) {
        requireTerminalFinalizationComplete(runtime);
        this.assertWakeBoundary(sessionId, runtime);
      }
    }
    const adapter = this.catalog.requireAdapter(runtime.record.provider);
    const submitKey = adapter.submitKey?.();
    return runtime.turns.submitInstruction({
      message,
      encoded: () => {
        // Native preflight awaits I/O; revalidate authority and operator quietness at the write.
        if (runtime.controller !== undefined && !wake) throw new InstructionRefusedError();
        if (wake) this.assertWakeBoundary(sessionId, runtime);
        return adapter.submitInput?.(message, runtime.record) ?? Buffer.from(`${message}\n`);
      },
      ...(submitKey === undefined ? {} : { submitKey }),
      source,
      metadata,
      ...(admission === undefined ? {} : { admission, beforeResubmit: () => {
        this.catalog.assertMayConsume(sessionId);
        if (wake && this.now() - (this.lastOperatorInput.get(runtime) ?? this.startedAt) < WAKE_OPERATOR_QUIET_MS) {
          throw new WakeHeldError("wake-operator-active");
        }
      } }),
      ...(instructionId === undefined ? {} : { instructionId }),
    });
  }

  verifyInstructionSubmission(sessionId: string, instructionId: string): void {
    this.catalog.requireRuntime(sessionId).turns.verifyInstructionSubmission(instructionId);
  }

  /**
   * Same session-scoped synchronous exclusion as the engine's deliveryHold/check/write path:
   * no await from this reading through submitInstruction's PTY write. Controller write also has
   * no await before recording bytes and writing them, so input cannot interleave with the gate.
   * The engine revalidates its turn/capture/readiness reservations and arms the existing verifier.
   */
  private assertWakeBoundary(sessionId: string, runtime: RuntimeSession): void {
    const hold = this.wakeHold(runtime);
    if (hold !== undefined) {
      this.heldWakes.set(sessionId, hold);
      if (hold === "wake-operator-active") this.armQuietBoundary(sessionId, runtime);
      throw new WakeHeldError(hold);
    }
    this.clearWakeHold(sessionId);
  }

  private wakeHold(runtime: RuntimeSession): WakeHoldReason | undefined {
    const truth = runtime.turns.projectTruth(); // Uses the provider composer reading from MIK-260.
    if (truth.state === "working" || truth.pendingInstructions > 0 || this.humanSubmissions.has(runtime)) {
      return "wake-turn-in-flight";
    }
    if (truth.composerOccupied) return "wake-composer-occupied";
    if (this.now() - (this.lastOperatorInput.get(runtime) ?? this.startedAt) < WAKE_OPERATOR_QUIET_MS) {
      return "wake-operator-active";
    }
    return undefined;
  }

  private clearWakeHold(sessionId: string): void {
    this.heldWakes.delete(sessionId);
    const timer = this.quietTimers.get(sessionId);
    if (timer !== undefined) clearTimeout(timer);
    this.quietTimers.delete(sessionId);
  }

  private armQuietBoundary(sessionId: string, runtime: RuntimeSession): void {
    if (this.quietTimers.has(sessionId)) return;
    const remaining = WAKE_OPERATOR_QUIET_MS - (this.now() - (this.lastOperatorInput.get(runtime) ?? this.startedAt));
    const timer = setTimeout(() => {
      this.quietTimers.delete(sessionId);
      if (this.catalog.sessions.get(sessionId) !== runtime || !this.heldWakes.has(sessionId)) return;
      const quiet = this.now() - (this.lastOperatorInput.get(runtime) ?? this.startedAt) >= WAKE_OPERATOR_QUIET_MS;
      if (!quiet) this.armQuietBoundary(sessionId, runtime);
      else {
        this.clearWakeHold(sessionId);
        this.bus.notifyDeliveryBoundary(sessionId);
      }
    }, Math.max(1, remaining));
    timer.unref?.();
    this.quietTimers.set(sessionId, timer);
  }

  /**
   * Answer the blocking provider prompt with one enumerated answer, on behalf of the broker.
   *
   * This is deliberately *not* `write`: no client identity, no free bytes. The engine resolves the
   * answer id through the domain's static key table against the dialog it can currently see, and
   * everything else is a refusal. Human control keeps priority exactly as it does for instructions —
   * a controlled session's dialogs belong to the operator holding the terminal.
   */
  async answerModal(
    sessionId: string,
    fingerprint: string,
    answer: string,
  ): Promise<ModalAnswerAttempt> {
    this.catalog.assertMayConsume(sessionId);
    const runtime = this.catalog.requireRuntime(sessionId);
    requireTerminalFinalizationComplete(runtime);
    if (runtime.record.executionState !== "active") {
      throw new RegistryError("SESSION_NOT_ACTIVE", "Session is not active");
    }
    if (runtime.controller !== undefined) {
      throw new RegistryError("SESSION_BUSY", "A human controller currently owns this thread");
    }
    requireInteractiveInput(runtime);
    const attempt = runtime.turns.answerModal({ fingerprint, answer });
    if (attempt.status === "pressed") {
      await this.catalog.appendEvent("session.modal_answered", sessionId, {
        provider: attempt.descriptor.provider,
        kind: attempt.descriptor.kind,
        fingerprint: attempt.descriptor.fingerprint,
        answer: attempt.answer.id,
      });
    }
    return attempt;
  }

  resize(sessionId: string, clientId: string | undefined, cols: number, rows: number): void {
    const runtime = this.catalog.requireRuntime(sessionId);
    requireTerminalFinalizationComplete(runtime);
    if (runtime.record.executionState !== "active") {
      throw new RegistryError("SESSION_NOT_ACTIVE", "Session is not active");
    }
    if (runtime.controller !== undefined && runtime.controller.clientId !== clientId) {
      throw new RegistryError("NOT_SESSION_CONTROLLER", "Another client controls this session");
    }
    requireSessionRuntime(runtime).resize(cols, rows);
  }

  snapshot(sessionId: string): Buffer {
    return this.catalog.requireRuntime(sessionId).sessionRuntime?.snapshot() ?? Buffer.alloc(0);
  }

  ownsProcess(sessionId: string): boolean {
    return this.catalog.requireRuntime(sessionId).sessionRuntime !== undefined;
  }

  isStopRequested(sessionId: string): boolean {
    return this.catalog.requireRuntime(sessionId).stopRequested;
  }

  stopRequestedAt(sessionId: string): string | undefined {
    return this.catalog.requireRuntime(sessionId).stopRequestedAt;
  }
}
