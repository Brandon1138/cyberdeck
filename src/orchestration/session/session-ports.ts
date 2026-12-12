import type { InstructionRecord, InstructionAdmission } from "../../domain/instruction.js";
import type { ModalAnswerAttempt } from "../../domain/modal-descriptor.js";
import type {
  SessionRecord,
  StartSessionRequest,
} from "../../domain/session.js";
import type { ScoutDecisionCard } from "../../domain/scout-output.js";
import type {
  ScoutArtifactKind,
  ScoutRuntimeState,
} from "../../domain/worker-profile.js";
import type {
  DeliveryHoldReason,
  InstructionLifecycleState,
  ProviderLimitTermination,
  WorkerTruth,
} from "../../domain/worker-truth.js";

export interface SessionLookupPort {
  get(sessionId: string): SessionRecord;
}

/** Internal only: admit activation/spawn after preparation, never initialization waits. */
export type LaunchAdmission = <T>(apply: () => Promise<T>) => Promise<T>;

/** Broker-internal identity, authorized against the resident journal before use. */
export interface LaunchReservation { sessionId: string; transitionId: string }

/** Evidence from the owning launch coordinator, never inferred from a PID or recovered record. */
export type LaunchOutcome = { kind: "owned"; session: SessionRecord }
  | { kind: "failed"; error: unknown } | { kind: "unresolved" };
export interface SessionLaunchOutcomePort {
  launchOutcome(reservation: LaunchReservation, generation: number): LaunchOutcome;
}

export interface SessionStartPort {
  start(
    request: StartSessionRequest,
    initialPrompt?: string,
    activate?: (record: SessionRecord) => Promise<void>,
    initialInstructionId?: string,
    admission?: LaunchAdmission,
    launchReservation?: LaunchReservation,
  ): Promise<SessionRecord>;
}

export interface PeerStartupInstruction {
  id: string;
  message: string;
  native?: boolean;
  /** Persist the instruction before the native provider process exists. */
  prepare(session: SessionRecord): Promise<void>;
}

export interface SessionResumePort {
  resume(sessionId: string): Promise<SessionRecord>;
}

export interface SessionProcessControlPort {
  ownsProcess(sessionId: string): boolean;
  isStopRequested(sessionId: string): boolean;
  stopRequestedAt(sessionId: string): string | undefined;
  stop(sessionId: string): Promise<void>;
  forceStop(sessionId: string): void | Promise<void>;
  /**
   * Press one enumerated answer at the worker's blocking provider prompt. The implementation
   * resolves the answer through the domain's static key table only — there is no byte payload in
   * this signature, deliberately.
   */
  answerWorkerModal(
    sessionId: string,
    fingerprint: string,
    answer: string,
  ): Promise<ModalAnswerAttempt>;
}

export interface SessionUpdatePort {
  onSessionUpdate(listener: (sessionId: string) => void): () => void;
}

export interface WorkerWaitTarget {
  sessionId: string;
  completionTarget: number;
}

export interface WorkerResultSnapshot {
  sessionId: string;
  name?: string;
  provider: string;
  model?: string;
  effort?: string;
  status:
    | "completed"
    | "needs-input"
    | "working"
    | "waiting"
    | "stalled"
    | "failed"
    | "stopped"
    | "exited"
    | "interrupted"
    | "budget_exhausted"
    /** The provider stopped itself on its own limits. Terminal, and the process may still be alive. */
    | "provider-limit";
  turnOutcome?: "cancelled";
  completedTurns: number;
  text: string;
  /**
   * The authoritative worker state this snapshot was projected from. `status` above answers "what
   * happened to the turn this wait asked about"; `truth` answers "what is this worker doing", and
   * both come from the same projection so a wait cannot disagree with `threads_list`.
   */
  truth: WorkerTruth;
  /** Whether the target turn's text is a provider turn or a screen scrape the broker settled for. */
  provenance?: "provider-transcript" | "terminal-replay" | "broker-lifecycle";
  providerLimit?: ProviderLimitTermination;
  /** Only on a completed target: whether this delivery is the first one for that completion. */
  retrieval?: "fresh" | "replay";
  completedAt?: string;
  stalledForSeconds?: number;
  stallReason?: "no-observed-progress-while-turn-in-flight";
  tokenCount?: number;
  profile?: "scout";
  effectiveState?: SessionRecord["effectiveState"];
  reportPath?: string;
  reportState?: ScoutRuntimeState["reportState"];
  terminalState?: ScoutRuntimeState["terminalState"];
}

export interface WorkerWaitResult {
  timedOut: boolean;
  results: WorkerResultSnapshot[];
}

export interface WorkerTruthQueryPort {
  list(): SessionRecord[];
  workerTruth(sessionId: string): WorkerTruth;
  waitForWorkerResults(
    targets: readonly WorkerWaitTarget[],
    timeoutMs: number,
    maxResultChars?: number,
  ): Promise<WorkerWaitResult>;
}

export interface ScoutArtifactRead {
  artifact: ScoutArtifactKind;
  text: string;
  afterByte: number;
  nextByte: number;
  totalBytes: number;
  complete: boolean;
}

export interface ScoutArtifactQueryPort {
  readScoutArtifact(
    sessionId: string,
    artifact: ScoutArtifactKind,
    afterByte?: number,
    maxBytes?: number,
  ): Promise<ScoutArtifactRead>;
  scoutDecisionCard(sessionId: string): ScoutDecisionCard | undefined;
}

/** What `submitInstruction` actually did, as opposed to what it hopes happened next. */
export interface InstructionDelivery {
  /**
   * Never stronger than `rendered`: submission is observed later, never claimed synchronously.
   * `undelivered` is the other terminal answer — the worker will not read this, ever.
   */
  state: "queued" | "rendered" | "undelivered";
  hold?: DeliveryHoldReason;
  detail?: string;
  /** Present when `rendered`: the turn ordinal that will answer this instruction. */
  expectedTurn?: number;
  at: string;
}

/** A transition the broker observed for an instruction it had already rendered. */
export interface InstructionStateUpdate {
  sessionId: string;
  instructionId: string;
  state: InstructionLifecycleState;
  at: string;
  turn?: number;
}

export interface SessionInstructionPort extends SessionLookupPort {
  /** Re-arm verification of existing rendered text; never render it again or reset its press count. */
  verifyInstructionSubmission?(sessionId: string, instructionId: string): void;
  onControllerReleased(listener: (sessionId: string) => void): () => void;
  onDeliveryBoundary(listener: (sessionId: string) => void): () => void;
  onInstructionState(listener: (update: InstructionStateUpdate) => void): () => void;
  submitInstruction(
    sessionId: string,
    message: string,
    source: "orchestrator" | "worker" | "broker",
    metadata?: Record<string, unknown>,
    instructionId?: string,
    admission?: InstructionAdmission,
  ): Promise<InstructionDelivery>;
}

export interface InstructionRepository {
  get?(id: string): Promise<InstructionRecord | undefined>;
  listUnsettled?(): Promise<InstructionRecord[]>;
  list(targetSessionId?: string): Promise<InstructionRecord[]>;
  put(record: InstructionRecord): Promise<void>;
}

export type { OrchestratorBindingLookup as OrchestratorBindingReader } from "../persistence-ports.js";
