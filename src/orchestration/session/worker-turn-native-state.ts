import type { SessionRecord } from "../../domain/session.js";
import type { CaptureWorkerTurns, ProviderTerminalActivity, ProviderWorkCycle, WorkerTurnObservation, WorkerTurnTranscriptPort } from "./worker-turn-ports.js";
import { projectWorkerTruth, type WorkerTruth } from "../../domain/worker-truth.js";
import { StringDecoder } from "node:string_decoder";

/** Carry the durable launch identity on every live and recovery source read. */
export function nativeTurnIdentity(record: SessionRecord): Omit<CaptureWorkerTurns, "turnNumber" | "fallbackText" | "allowFallback"> {
  return { sessionId: record.id, provider: record.provider, cwd: record.cwd, createdAt: record.createdAt,
    ...(record.kind === "orchestrator" && (record.provider === "antigravity" || record.provider === "grok")
      ? { orchestratorGeneration: record.generation ?? 1 } : {}),
    initialInstructionId: record.initialInstructionId, codexMarkerRequired: record.codexActorMarker === true };
}

export async function readNativeMessages(transcripts: WorkerTurnTranscriptPort | undefined, record: SessionRecord, turnNumber: number) {
  return transcripts?.readTranscriptMessages?.({ ...nativeTurnIdentity(record), turnNumber }) ?? [];
}

export function pendingExitTruth(completedTurns: number, canonicalTurns: number, pendingInstructions: number): WorkerTruth {
  return { ...projectWorkerTruth({ executionState: "active", exitCode: null, activity: "unknown",
    composer: { modalOpen: false, occupied: false }, completedTurns, canonicalTurns, pendingInstructions,
  }), detail: "Provider process exited; final completion evidence is being settled" };
}

/** Exactly bound native activity, fenced against newer screen/input and process generations. */
export class NativeTurnActivity {
  available = false;
  refused = false;
  private view?: { activity: ProviderTerminalActivity; revision: number; current: boolean };
  private seenEvidence?: string;
  private seenTurnId: string | undefined;
  private readonly closedNativeIds = new Set<string>();
  private screenRevision = -1;
  private lastWorkingAt = 0;
  private lastBusyRevision = -1;
  private starting = false;
  private workCycle: ProviderWorkCycle | undefined;
  private inputAt?: string;
  private generationStartedAt: string;
  private resumed = false;
  private bootstrapRevision = -1;
  private stream = "";
  private streamDecoder = new StringDecoder("utf8");
  private streamActivity: ProviderTerminalActivity = "unknown";

  private antigravityRedraw?: { turn: number; revision: number; changed: number; first: number };

  /** The provider can keep animating while another Stop hook is running. */
  afterStop(observation: WorkerTurnObservation, capture: number, revision: number, active: boolean,
    activity: ProviderTerminalActivity, input: () => { inputReady?: boolean; occupied: boolean; modalOpen: boolean },
    now: number): WorkerTurnObservation | undefined {
    if (observation.provider !== "antigravity" || !observation.nativeSourceAvailable || !observation.turns.length) return observation;
    const field = input();
    if (active && capture === revision && activity === "awaiting-input" && field.inputReady && !field.occupied && !field.modalOpen) {
      delete this.antigravityRedraw;
      return observation;
    }
    const turn = observation.turnNumber;
    if (active && activity !== "needs-input") {
      let stamp = this.antigravityRedraw;
      if (!stamp || stamp.turn !== turn) this.antigravityRedraw = stamp = { turn, revision, changed: now, first: now };
      if (stamp.revision !== revision) { stamp.revision = revision; stamp.changed = now; }
      if (now - stamp.changed < 1_500 && now - stamp.first < 30_000) return undefined;
    }
    delete this.antigravityRedraw;
    const { nativeReadiness: _readiness, ...completion } = observation;
    return completion;
  }

  constructor(createdAt: string) { this.generationStartedAt = createdAt; }

  reset(startedAt: string): void {
    delete this.antigravityRedraw;
    this.available = false; this.refused = false;
    delete this.view;
    delete this.seenEvidence;
    this.seenTurnId = undefined;
    delete this.inputAt;
    this.screenRevision = -1; this.lastWorkingAt = 0;
    this.lastBusyRevision = -1; this.starting = false;
    this.workCycle = undefined;
    this.generationStartedAt = startedAt;
    this.resumed = true;
    this.bootstrapRevision = -1;
    this.stream = "";
    this.streamDecoder = new StringDecoder("utf8");
    this.streamActivity = "unknown";
  }

  noteInput(at: string): void { this.inputAt = at; delete this.view; this.screenRevision = -1; this.bootstrapRevision = -1; }
  // Terminal setup can emit Working titles before any model input. Exact empty native history
  // supersedes that old presentation; current work/composer/revision gates still own admission.
  pristine(): boolean { return !this.resumed && this.inputAt === undefined; }
  bootstrapReady(revision: number): boolean { return this.pristine() && this.bootstrapRevision === revision; }
  admit(revision: number): void {
    // An admission fence is not provider input. Preserve the already known idle boundary while
    // preflight drains historical receipts; actual bytes invalidate it through noteInput.
    if (this.view?.revision === revision - 1 && this.view.activity === "awaiting-input") this.view.revision = revision;
    if (this.bootstrapReady(revision - 1)) {
      this.bootstrapRevision = revision;
      if (this.screenRevision === revision - 1) this.screenRevision = revision;
    }
    if (this.screenRevision === revision - 1 && this.inputAt === undefined && this.lastWorkingAt === 0) this.screenRevision = revision;
  }
  committed(turns: readonly { data?: Record<string, unknown> | undefined }[]): void {
    for (const turn of turns) {
      if (turn.data?.transport !== "provider-native") continue;
      if (typeof turn.data.semanticTurnId === "string") this.closedNativeIds.add(turn.data.semanticTurnId);
      if (typeof turn.data.nativeActivityId === "string") this.closedNativeIds.add(`activity:${turn.data.nativeActivityId}`);
    }
    while (this.closedNativeIds.size > 100_000) this.closedNativeIds.delete(this.closedNativeIds.values().next().value!);
  }
  observeScreen(revision: number, activity: ProviderTerminalActivity = "unknown", at = Date.now(), starting = false,
    workCycle?: ProviderWorkCycle): void {
    const bootstrapRedraw = this.bootstrapReady(this.screenRevision) && activity === "awaiting-input"
      && !starting && !workCycle?.active;
    this.screenRevision = revision;
    if (bootstrapRedraw) this.bootstrapRevision = revision;
    if (activity !== "unknown") this.starting = starting && activity === "working";
    if (workCycle !== undefined && workCycle.id !== this.workCycle?.id) {
      this.lastWorkingAt = at;
      this.lastBusyRevision = revision;
    }
    const closingCycle = workCycle !== undefined && !workCycle.active
      && this.workCycle?.active === true && this.workCycle.id === workCycle.id;
    this.workCycle = workCycle;
    // The done marker can arrive before the same chunk erases its old Working footer.
    // Closing the known interval is not a new interval or unannounced provider work.
    const cycleRedraw = workCycle?.active === true || closingCycle;
    // MCP initialization is terminal setup, not evidence of a provider turn after the native end.
    if (activity === "working" && !this.starting && !cycleRedraw) this.lastWorkingAt = at;
    if ((activity === "working" && !this.starting && !cycleRedraw) || activity === "needs-input") this.lastBusyRevision = revision;
    if ((activity === "awaiting-input" || activity === "unknown" || cycleRedraw) && this.view?.current
      && this.view.activity === "awaiting-input" && this.view.revision >= this.lastBusyRevision) {
      // A resize or unclassified repaint is not input and does not start a provider turn.
      this.view.revision = revision;
    }
  }
  ownsCurrentEnd(revision: number): boolean {
    return !this.starting && !this.workCycle?.active && this.view?.revision === revision && this.view.current && this.view.activity === "awaiting-input";
  }

  currentEndCommitted(revision: number): boolean {
    return this.ownsCurrentEnd(revision) && ((this.seenTurnId !== undefined && this.closedNativeIds.has(this.seenTurnId))
      || (this.seenEvidence !== undefined && this.closedNativeIds.has(`activity:${this.seenEvidence}`)));
  }

  needsReadiness(screen: ProviderTerminalActivity, revision: number): boolean {
    return this.available && !this.refused && !this.starting && !this.workCycle?.active
      && screen === "awaiting-input" && this.activity(screen, revision) === "unknown";
  }

  turns(observation: WorkerTurnObservation, revision: number,
    rendered: readonly { expectedTurn: number; renderedAt: string }[] = []): WorkerTurnObservation["turns"] {
    const turns = observation.turns;
    if (observation.nativeSourceAvailable !== true) return turns;
    const seen = new Set<string>();
    let accepted = 0;
    return turns.filter(turn => {
      const id = `${observation.provider}:${turn.providerTurnId}`;
      if (seen.has(id) || this.closedNativeIds.has(id)
        || (typeof turn.data?.nativeActivityId === "string" && this.closedNativeIds.has(`activity:${turn.data.nativeActivityId}`))) return false;
      seen.add(id);
      const input = rendered.find(entry => entry.expectedTurn === observation.turnNumber + accepted);
      // Native writes can lag preflight. A late older receipt never owns a newer rendered input;
      // leave it unassigned until a current receipt or a later recovery can account for history.
      if (turn.transport === "provider-native" && input !== undefined
        && (turn.data?.nativeTimestampKnown === false || observation.nativeActivityEvidence?.occurredAt === undefined || !Number.isFinite(Date.parse(turn.providerOccurredAt))
          || Date.parse(turn.providerOccurredAt) < Date.parse(input.renderedAt))) return false;
      accepted += 1;
      return true;
    });
  }

  /** The declared one-shot Cursor JSON transport has native progress, never a terminal composer. */
  observeHeadless(chunk: Buffer): ProviderTerminalActivity {
    this.stream += this.streamDecoder.write(chunk);
    let newline: number;
    while ((newline = this.stream.indexOf("\n")) >= 0) {
      const line = this.stream.slice(0, newline); this.stream = this.stream.slice(newline + 1);
      try {
        const frame = JSON.parse(line) as { type?: string; message?: { role?: string } };
        if (frame.type === "assistant" && frame.message?.role === "assistant") this.streamActivity = "working";
        else if (frame.type === "result") this.streamActivity = "unknown"; // Final verification belongs to Scout supervision.
      } catch { /* Unrecognized stream output proves no activity or completion. */ }
    }
    if (this.stream.length > 1024 * 1024) { this.stream = ""; this.streamActivity = "unknown"; }
    return this.streamActivity;
  }

  observe(observation: WorkerTurnObservation, captureRevision: number, currentRevision: number): boolean {
    if (observation.nativeSourceAvailable === undefined) return false;
    const before = this.activity("unknown", currentRevision);
    const previousAvailability = this.available, previousRefusal = this.refused;
    this.bootstrapRevision = observation.nativeBootstrap && this.pristine() && captureRevision === currentRevision
      && !this.starting && !this.workCycle?.active && observation.turns.length === 0
      && (observation.nativeSourceStatus === "missing" || observation.nativeSourceStatus === "unbound")
      && Date.parse(observation.nativeBootstrap.observedAt) >= Math.max(Date.parse(this.generationStartedAt), this.lastWorkingAt) ? currentRevision : -1;
    this.refused = observation.nativeSourceStatus === "unbound" || observation.nativeSourceStatus === "conflict"
      || observation.nativeSourceStatus === "source-error" || observation.nativeSourceReason === "NATIVE_COMPLETION_BOUNDARY_MISSING";
    this.available = observation.nativeSourceAvailable;
    // A read outage masks the last bound observation; it does not consume its identity.
    // Keep the view so the same receipt can recover after the read succeeds. Real input,
    // generation reset and newer busy screen revisions still fence it independently.
    if (this.available) {
      const evidence = observation.nativeActivityEvidence;
      const occurredAt = evidence?.occurredAt;
      const newEvidence = evidence !== undefined && this.seenEvidence !== evidence.id;
      if (evidence !== undefined && captureRevision === currentRevision) {
        this.seenEvidence = evidence.id;
        this.seenTurnId = evidence.providerTurnId === undefined ? undefined : `${observation.provider}:${evidence.providerTurnId}`;
      }
      const currentGeneration = evidence !== undefined && (occurredAt === undefined
        ? !this.resumed && this.inputAt === undefined && !(observation.nativeActivity === "idle" && this.lastWorkingAt > 0)
        : Number.isFinite(Date.parse(occurredAt)) && Date.parse(occurredAt) >= Math.max(
          Date.parse(this.generationStartedAt), this.inputAt === undefined ? 0 : Date.parse(this.inputAt),
          observation.nativeActivity === "idle" ? this.lastWorkingAt : 0));
      const activity = !currentGeneration ? "unknown"
        : observation.nativeActivity === "working" ? "working"
          : observation.nativeActivity === "idle" ? "awaiting-input" : "unknown";
      if (newEvidence && captureRevision === currentRevision) {
        this.view = { activity, revision: currentRevision, current: currentGeneration };
      }
      const ready = observation.nativeReadiness;
      if (!this.refused && ready && ready.nativeSessionId === observation.nativeSessionId
        && observation.nativeActivity === "idle" && evidence !== undefined
        && occurredAt !== undefined && Number.isFinite(Date.parse(occurredAt))
        && Date.parse(occurredAt) >= Math.max(Date.parse(this.generationStartedAt), this.inputAt === undefined ? 0 : Date.parse(this.inputAt))
        && captureRevision === currentRevision && !this.starting && !this.workCycle?.active
        && Number.isFinite(Date.parse(ready.observedAt)) && Date.parse(ready.observedAt) >= Math.max(
          Date.parse(this.generationStartedAt), this.inputAt === undefined ? 0 : Date.parse(this.inputAt), this.lastWorkingAt)) {
        this.view = { activity: "awaiting-input", revision: currentRevision, current: true };
      }
    }
    return previousAvailability !== this.available || previousRefusal !== this.refused || before !== this.activity("unknown", currentRevision);
  }

  activity(screen: ProviderTerminalActivity, revision: number): ProviderTerminalActivity {
    if (this.bootstrapReady(revision) && screen === "awaiting-input" && this.screenRevision === revision) return screen;
    if (this.refused) return screen === "needs-input" || screen === "working" ? screen : "unknown";
    if (screen === "needs-input" || !this.available) return screen;
    if (this.starting || this.workCycle?.active) return "working";
    // A positively ready startup surface belongs to this process, independently of historical
    // native ends. It permits first input, without attributing old completion effects to resume.
    if (screen === "awaiting-input" && this.screenRevision === revision && this.inputAt === undefined
      && this.lastWorkingAt === 0 && (this.view === undefined || !this.view.current || this.view.activity === "unknown")) return screen;
    if (this.view?.revision === revision) return screen === "working" && (!this.view.current || this.view.activity === "unknown") ? "working" : this.view.activity;
    if (screen === "working" || (this.view?.current && this.view.activity === "working")) return "working";
    if (this.view?.current && this.view.activity === "awaiting-input"
      && this.view.revision >= this.lastBusyRevision
      && screen === "awaiting-input" && this.screenRevision === revision) return screen;
    return "unknown";
  }
}

export function hasNativeProvider(record: SessionRecord): boolean {
  return record.provider === "claude" || record.provider === "codex"
    || ((record.kind === "worker" || record.kind === "orchestrator")
      && (record.provider === "antigravity" || record.provider === "grok"));
}

export function supportsNativeTurnObservation(record: SessionRecord, suppressed: boolean): boolean {
  return record.executionState === "active" && !suppressed && record.profile !== "scout" && hasNativeProvider(record);
}

export function nativeReadFailure(record: SessionRecord, turnNumber: number): WorkerTurnObservation {
  return { sessionId: record.id, provider: record.provider, turnNumber, turns: [], nativeSourceAvailable: false,
    nativeSourceStatus: "source-error", nativeFallbackAllowed: false, nativeActivity: "unknown" };
}

export function hasNativeTurnPort(transcripts: WorkerTurnTranscriptPort | undefined): boolean {
  return transcripts?.observeProviderTurns !== undefined && transcripts.commitProviderTurns !== undefined;
}
