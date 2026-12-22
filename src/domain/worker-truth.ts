import { z } from "zod";
import type { WorkerModalDescriptor } from "./modal-descriptor.js";
import type { SessionExecutionState, ThreadAttentionState } from "./session.js";

/**
 * The single authoritative per-worker state machine.
 *
 * Before this module every surface answered "what is this worker doing" from its own evidence:
 * `cyberdeck_workers_wait` from the completion ledger, `cyberdeck_threads_list` from the persisted
 * `executionState`/`attentionState` pair, and `cyberdeck_worker_events` from the coordination
 * substrate's lease lifecycle. They disagreed in public — a wait reporting completed turns while the
 * listing reported `active` + `done`, a worker "completed" with zero semantic turns — and an
 * orchestrator had no way to tell which one was lying.
 *
 * `projectWorkerTruth` is the only place a worker's state is decided. Every surface renders the
 * value it returns, so two surfaces can differ in *detail* but never in *verdict*.
 */

/**
 * What the worker is doing, in one word.
 *
 * These are deliberately not the same vocabulary as `SessionExecutionState`. That enum describes an
 * OS process; this one describes an agent. A process that is `active` covers a worker that is
 * thinking, one that is blocked behind a permission modal, and one sitting on an unsent buffer —
 * three situations an orchestrator must act on differently.
 */
export const WorkerTruthStateSchema = z.enum([
  /** Provider process launched, no turn observed yet. */
  "starting",
  /** A provider turn is in flight. */
  "working",
  /** A blocking provider prompt (permission, trust, approval) owns the UI. Nothing will run. */
  "blocked-modal",
  /** Unsent text is sitting in the provider's input surface and no turn is in flight. */
  "blocked-composer",
  /** Alive, input surface clear, nothing in flight. Ready for the next instruction. */
  "idle",
  /** A known in-flight turn has shown no observed progress for the configured window. */
  "stalled",
  /** The available evidence does not establish current provider activity. */
  "unknown",
  /** Stop requested, but process termination has not been observed yet. */
  "stopping",
  /** The broker lost a live generation without observing its process exit. */
  "interrupted",
  /** Terminal: the provider refused to continue on its own limits (session cap, prompt length). */
  "provider-limit",
  /** Terminal: an unrecoverable provider fault, possibly with the OS process still alive. */
  "errored",
  /** Terminal: stopped on request. */
  "stopped",
  /** Terminal: exited on its own. */
  "exited",
  /** Terminal: exited non-zero, or a profile-specific failure. */
  "failed",
]);

export type WorkerTruthState = z.infer<typeof WorkerTruthStateSchema>;

const TERMINAL_STATES: ReadonlySet<WorkerTruthState> = new Set([
  "provider-limit",
  "errored",
  "stopped",
  "exited",
  "failed",
  "interrupted",
]);

export function isTerminalWorkerTruth(state: WorkerTruthState): boolean {
  return TERMINAL_STATES.has(state);
}

/**
 * A provider that stopped itself on its own limits.
 *
 * These used to reach nobody. A Claude session that hit its five-hour cap, or refused a prompt for
 * being too long, printed the notice into its own transcript and then sat there: `executionState`
 * stayed `active`, the wait kept waiting, and the only way to learn the worker was dead was to
 * attach and read the pane. They are terminal, they are not faults, and the remedy differs per kind,
 * so they carry their own kind rather than collapsing into `errored`.
 */
export const ProviderLimitKindSchema = z.enum(["session-limit", "prompt-too-long"]);

export const ProviderLimitTerminationSchema = z.object({
  kind: ProviderLimitKindSchema,
  /** Operator-facing summary, short enough to sit in a transcript line. */
  reason: z.string(),
  /** The matched provider text, bounded so a terminal dump cannot land in the catalog. */
  detail: z.string(),
});

export type ProviderLimitKind = z.infer<typeof ProviderLimitKindSchema>;
export type ProviderLimitTermination = z.infer<typeof ProviderLimitTerminationSchema>;

/**
 * Why a session stopped, recorded on the durable session record.
 *
 * `executionState` cannot carry this. It answers a question about an OS process, and the whole point
 * of a provider limit is that the process is usually still running. Keeping the reason beside the
 * record rather than inside that enum also means recovery, the fleet view, and every exhaustive
 * switch over execution states keep working unchanged.
 */
export const SessionTerminationSchema = z.object({
  kind: z.enum(["session-limit", "prompt-too-long", "provider-fault", "startup-exit"]),
  reason: z.string().max(240),
  detail: z.string().max(240),
  at: z.iso.datetime(),
});

export type SessionTermination = z.infer<typeof SessionTerminationSchema>;

/**
 * Read a durable termination back as the in-memory limit it came from.
 *
 * A provider limit outlives the process that hit it, and the broker that observed it does not
 * outlive a restart. Without this, a worker stopped by a usage cap comes back from recovery as a
 * generic `failed` — the operator is told the process died rather than that the account is capped
 * until 3:00pm, which is the difference between "retry" and "wait".
 */
export function providerLimitFromTermination(
  termination: SessionTermination | undefined,
): ProviderLimitTermination | undefined {
  if (termination === undefined || termination.kind === "provider-fault" || termination.kind === "startup-exit") return undefined;
  return { kind: termination.kind, reason: termination.reason, detail: termination.detail };
}

/** What the input surface of the provider TUI is holding. */
export interface ComposerObservation {
  /** Positive recognition of an empty input surface, distinct from an unrecognized screen. */
  inputReady?: boolean;
  /** A blocking prompt (permission, trust, approval) owns the UI. */
  modalOpen: boolean;
  /** Unsent text is sitting in the composer. Best-effort; see `runtime/composer-state.ts`. */
  occupied: boolean;
  /** The exact rendered line that proved `occupied`, for diagnostics. */
  evidence?: string;
  /**
   * The text read out of the input line itself, when `occupied` was proved by reading it rather
   * than by a hint beside it. This is what the broker compares against the instruction it rendered
   * before it presses Enter again: a hint says *something* is unsent, the content says *what*.
   */
  content?: string;
}

export interface WorkerTruthInput {
  executionState: SessionExecutionState;
  exitCode: number | null;
  attentionState?: ThreadAttentionState;
  /** Derived from the PTY replay by `providerTerminalActivity`. */
  activity: "working" | "awaiting-input" | "needs-input" | "unknown";
  composer: ComposerObservation;
  /** This process generation has not yet exposed a safe terminal input boundary. */
  awaitingInputReady?: boolean;
  /** Delivery is held at the input boundary, independent of rendered drafts. */
  deliveryHeld?: boolean;
  /** An unrecognized startup screen exceeded the bounded startup window. */
  startupStalledForSeconds?: number;
  startupEvidence?: string;
  terminationReason?: string;
  /** Turns the broker has counted, canonical or replay-derived. */
  completedTurns: number;
  /** Subset of `completedTurns` backed by a provider-native transcript turn. */
  canonicalTurns: number;
  /** Instructions accepted by the broker that the provider has not consumed. */
  pendingInstructions: number;
  /** Set once the provider stopped itself on its own limits. */
  providerLimit?: ProviderLimitTermination | undefined;
  termination?: SessionTermination | undefined;
  stalledForSeconds?: number | undefined;
  /** A Scout's own terminal verdict, which outranks process-shaped guessing. */
  scoutTerminalState?: "complete" | "failed" | "budget_exhausted" | undefined;
  scoutTaskSucceeded?: boolean;
  /** True once a stop was requested, so an exit is reported as `stopped` rather than `exited`. */
  stopRequested?: boolean | undefined;
  /** The structured reading of the blocking prompt, when the caller derived one. */
  modal?: WorkerModalDescriptor | undefined;
}

export interface WorkerTruth {
  lastConfirmed?: { state: WorkerTruthState; at: string };
  state: WorkerTruthState;
  terminal: boolean;
  completedTurns: number;
  canonicalTurns: number;
  pendingInstructions: number;
  composerOccupied: boolean;
  modalOpen: boolean;
  /** Only a profile's verified structured result can establish task success. */
  taskOutcome?: "unknown" | "succeeded";
  /**
   * Which prompt owns the UI and what answers it, present only in `blocked-modal`. Carrying it on
   * the truth is what lets every surface (threads_list, worker_events, workers_wait) describe the
   * same dialog identically — and what `worker_ctl answer_modal` verifies its fingerprint against.
   */
  modal?: WorkerModalDescriptor;
  providerLimit?: ProviderLimitTermination;
  stalledForSeconds?: number;
  /** The progress watchdog is a wait signal, not proof of provider failure. */
  stallKind?: "startup" | "no-progress";
  inputReadiness?: "delivery-held" | "unconfirmed";
  /** One sentence an orchestrator can act on without reading anything else. */
  detail: string;
}

/**
 * Decide a worker's state from everything observed about it, in one place.
 *
 * The order below is the whole contract. It reads highest-authority evidence first: a provider that
 * declared its own limit outranks the process outcome that followed it, an errored provider outranks
 * a PTY that is still open, and a blocking modal outranks the "working" spinner that a modal is
 * often drawn on top of.
 */
export function projectWorkerTruth(input: WorkerTruthInput): WorkerTruth {
  const base = {
    completedTurns: input.completedTurns,
    canonicalTurns: input.canonicalTurns,
    pendingInstructions: input.pendingInstructions,
    composerOccupied: input.composer.occupied,
    modalOpen: input.composer.modalOpen,
    taskOutcome: input.scoutTerminalState === "complete" && input.scoutTaskSucceeded === true
      ? "succeeded" as const : "unknown" as const,
    ...(input.providerLimit === undefined ? {} : { providerLimit: input.providerLimit }),
  };
  const settle = (state: WorkerTruthState, detail: string): WorkerTruth => ({
    ...base,
    state,
    terminal: isTerminalWorkerTruth(state),
    detail,
  });

  // A provider that named its own limit is the most specific verdict available, and it stays the
  // verdict after the process exits: "hit the session cap" is actionable, "exited 1" is not.
  if (input.providerLimit !== undefined) {
    return settle("provider-limit", input.providerLimit.reason);
  }
  if (input.scoutTerminalState === "budget_exhausted") {
    return settle("stopped", "Scout budget exhausted before a decision card was verified");
  }
  if (input.scoutTerminalState === "failed") {
    return settle("failed", "Scout failed without a verified decision card");
  }
  if (input.executionState === "errored") {
    return settle("errored", "Provider session took an unrecoverable fault");
  }
  if (input.termination?.kind === "provider-fault") {
    return settle("errored", input.termination.reason);
  }
  if (input.executionState === "cancelled") {
    if (input.attentionState === "interrupted") {
      return settle("interrupted", "Broker lost the previous process generation; its exit was not observed");
    }
    if (input.exitCode === null && (input.stopRequested === true || input.attentionState === "stopping")) {
      return settle("stopping", "Stop requested; waiting for the provider process to exit");
    }
    return settle("stopped", "Stopped on request");
  }
  if (input.executionState === "failed") {
    return settle("failed", `Provider process exited ${input.exitCode ?? "abnormally"}`);
  }
  if (input.executionState === "exited") {
    const stopped = input.stopRequested === true || input.attentionState === "stopped";
    return settle(
      stopped ? "stopped" : "exited",
      stopped ? "Stopped on request" : input.terminationReason ?? "Provider process exited cleanly",
    );
  }
  if (input.executionState === "starting") {
    return settle("starting", "Provider process launching");
  }
  if (input.stopRequested === true && input.exitCode === null) {
    return settle("stopping", "Stop requested; waiting for the provider process to exit");
  }

  // A modal is drawn over whatever was on screen, so it outranks the activity underneath it. The
  // composer flag is still reported: an instruction that landed in the buffer behind a modal is the
  // exact shape of the MIK-64 incident and must stay visible.
  if (input.composer.modalOpen || input.activity === "needs-input") {
    const settled = settle(
      "blocked-modal",
      input.composer.occupied
        ? "Blocked on a provider prompt with unsent text in the composer"
        : "Blocked on a provider prompt; no turn will run until it is answered",
    );
    if (input.modal?.kind === "workspace-trust" && ["claude", "codex"].includes(input.modal.provider)) {
      return { ...settled, modal: input.modal, detail: input.modal.answers.length === 0
        ? "Folder trust needs operator inspection. No verified answer is available for this screen."
        : "Folder trust requires an operator modal-answers grant on the primary repository. Inspect the path and use worker_ctl answer_modal or cyberdeck_orchestrator_answer_modal with this fingerprint and an offered answer." };
    }
    return input.modal === undefined ? settled : { ...settled, modal: input.modal };
  }
  if (input.composer.occupied && input.activity !== "working") {
    return settle(
      "blocked-composer",
      "Unsent text is sitting in the provider composer; no turn is running",
    );
  }
  if (input.awaitingInputReady === true && input.activity !== "working") {
    if (input.completedTurns > 0) {
      const reason = input.deliveryHeld ? "Message held until the input box is ready" : "Input readiness is unconfirmed";
      return {
        ...settle("unknown", `${reason} after ${input.completedTurns} settled turn(s)`),
        inputReadiness: input.deliveryHeld ? "delivery-held" : "unconfirmed",
      };
    }
    if (input.startupStalledForSeconds !== undefined) return {
      ...settle("stalled", `Provider startup needs attention after ${input.startupStalledForSeconds}s: no recognized input surface${input.startupEvidence ? `; ${input.startupEvidence}` : ""}`),
      stalledForSeconds: input.startupStalledForSeconds,
      stallKind: "startup",
    };
    return settle("starting", "Waiting for a recognized provider input surface; automated instructions remain queued");
  }
  if (input.stalledForSeconds !== undefined) {
    return {
      ...settle("stalled", `No observed turn progress for ${input.stalledForSeconds}s; this does not prove a deadlock`),
      stalledForSeconds: input.stalledForSeconds,
      stallKind: "no-progress",
    };
  }
  if (input.activity === "working") {
    return settle("working", "Provider turn in flight");
  }
  if (input.activity !== "awaiting-input" && input.composer.inputReady !== true) {
    return settle("unknown", "Current provider activity is unrecognized; no idle or completion claim is available");
  }
  return settle(
    "idle",
    input.pendingInstructions > 0
      ? `Idle with ${input.pendingInstructions} instruction(s) accepted but not yet submitted`
      : `Idle after ${input.completedTurns} settled turn(s)`,
  );
}

/**
 * The instruction lifecycle, which is a different question from the worker's.
 *
 * `cyberdeck_thread_message` used to answer `delivered` the instant the payload was written at a
 * PTY. Writing bytes at a terminal is not delivery: at a permission modal the full instruction sat
 * in the composer, unsent, while the caller had already been told it landed. These six states name
 * the six things that were being conflated, and each transition is only taken on evidence.
 */
export const InstructionLifecycleStateSchema = z.enum([
  /** (1) The broker validated and durably recorded it. Nothing has reached the provider. */
  "accepted",
  /** (2) Waiting for a safe boundary; deliveryAttemptAt, when present, fences an unknown write outcome. */
  "queued",
  /** (3) Written into the provider's input surface. Visible, not consumed. */
  "rendered",
  /** (4) The provider consumed the input surface. */
  "submitted",
  /** (5) A provider turn started for this instruction. */
  "acknowledged",
  /** (6) The canonical provider turn for this instruction completed. */
  "completed",
  /** Terminal: the worker went terminal before the provider ever consumed it. */
  "undelivered",
  /** Terminal: withdrawn before submission, or cancelled by an authoritative provider abort. */
  "cancelled",
]);

export type InstructionLifecycleState = z.infer<typeof InstructionLifecycleStateSchema>;

const INSTRUCTION_TRANSITIONS: Readonly<
  Record<InstructionLifecycleState, readonly InstructionLifecycleState[]>
> = {
  accepted: ["queued", "rendered", "undelivered", "cancelled"],
  queued: ["rendered", "undelivered", "cancelled"],
  // Nothing goes back from `rendered`: bytes written at a terminal cannot be unwritten. The only
  // protection against a polluted composer is refusing to write, which is why `queued` exists.
  rendered: ["submitted", "undelivered", "cancelled"],
  submitted: ["acknowledged", "completed", "undelivered", "cancelled"],
  acknowledged: ["completed", "undelivered", "cancelled"],
  completed: [],
  undelivered: [],
  cancelled: [],
};

export function instructionTransitionAllowed(
  from: InstructionLifecycleState,
  to: InstructionLifecycleState,
): boolean {
  return INSTRUCTION_TRANSITIONS[from].includes(to);
}

/**
 * Advance an instruction, refusing any move the table does not allow.
 *
 * Returning the current state for a disallowed move rather than throwing is deliberate: the callers
 * are observation paths driven by PTY output, and a late duplicate observation must not become an
 * exception on the broadcast path.
 */
export function advanceInstruction(
  from: InstructionLifecycleState,
  to: InstructionLifecycleState,
): InstructionLifecycleState {
  return instructionTransitionAllowed(from, to) ? to : from;
}

/** True once the provider has consumed the payload; the only honest basis for a delivery claim. */
export function instructionReachedProvider(state: InstructionLifecycleState): boolean {
  return state === "submitted" || state === "acknowledged" || state === "completed";
}

/** Why an instruction is sitting in `queued` rather than being written. */
export const DeliveryHoldReasonSchema = z.enum([
  /** A human controller owns the thread; human control always has priority. */
  "human-controller",
  /** A blocking provider prompt owns the UI. Writing now would land in the composer, unsent. */
  "provider-modal",
  /** The composer already holds text; appending would corrupt whatever is there. */
  "composer-occupied",
  /** This process generation has not positively established an input-ready terminal. */
  "provider-starting",
  /**
   * A turn is already in flight. Writing now would give the instruction the ordinal of a turn that
   * started before it existed, so that older turn's answer would settle the wait asking about it.
   */
  "provider-busy",
  "launch-pending",
  "input-consumption-pending",
  "completion-commit-pending",
  "completion-commit-failed",
  "input-retirement-pending",
  "input-retirement-failed",
  "completion-evidence-pending",
  "native-evidence-unavailable",
  "admission-in-progress",
  "completion-restore-pending",
  "completion-reconcile-pending",
  "observation-changed",
  /** The worker is terminal and will never consume anything. */
  "worker-terminal",
]);

export type DeliveryHoldReason = z.infer<typeof DeliveryHoldReasonSchema>;

export const DELIVERY_HOLD_DETAIL: Readonly<Record<DeliveryHoldReason, string>> = {
  "human-controller": "A human controller currently owns this thread",
  "provider-modal": "The worker is blocked at a provider prompt; the instruction is held until it clears",
  "composer-occupied": "The worker's composer already holds unsent text; the instruction is held until it clears",
  "provider-starting": "Provider input readiness is unconfirmed; the instruction remains queued until a recognized empty composer appears. Inspect the provider if startup does not finish",
  "provider-busy": "The worker is mid-turn; the instruction is held until that turn finishes so it is answered by its own turn",
  "launch-pending": "Waiting for the native launch receipt; native reconciliation retries automatically. Inspect the bound transcript if it never arrives",
  "input-consumption-pending": "Prior input was rendered but consumption is unconfirmed; submission verification and native reconciliation own recovery. Do not resend its text",
  "completion-commit-pending": "Waiting for the durable completion commit to settle; its settlement triggers retry",
  "completion-commit-failed": "Delivery failed: completion journal ownership is uncertain. Preserve the journal and reconcile its receipts before resuming this worker; no new input was written",
  "input-retirement-pending": "Waiting for prior generation input targets to retire; retirement settlement triggers retry",
  "input-retirement-failed": "Delivery failed: prior generation input retirement failed. Inspect and reconcile the retained instruction targets before resuming; no new input was written",
  "completion-evidence-pending": "Waiting for exact reserved completion evidence; native reconciliation and capture settlement retry automatically. Inspect the bound transcript if evidence remains missing",
  "native-evidence-unavailable": "Native activity cannot be established; native reconciliation retries automatically. Inspect transcript availability, binding and completion boundaries if this persists",
  "admission-in-progress": "Another input admission owns the worker; its release triggers retry",
  "completion-restore-pending": "Completion ledger restoration is unavailable; native reconciliation retries. Inspect the completion ledger if this persists",
  "completion-reconcile-pending": "Completion reconciliation has not settled; native reconciliation retries without terminal output",
  "observation-changed": "Input or terminal activity changed during admission; retry requires the current generation's safe boundary",
  "worker-terminal": "The worker is terminal and cannot consume this instruction",
};

/** A failed durable reservation cannot be retried or released by pretending the provider is idle. */
export function deliveryHoldFailed(hold: DeliveryHoldReason): boolean {
  return hold === "completion-commit-failed" || hold === "input-retirement-failed";
}
