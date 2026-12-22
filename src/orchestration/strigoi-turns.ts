import { type StrigoiIdentity, type StrigoiPacketRef, type StrigoiArtifactRef } from "../domain/strigoi.js";
import { parseRecoveryAdoption } from "../domain/strigoi-recovery-receipt.js";
import type { ThreadEvent } from "../domain/thread.js";
import type { WorkerTruth } from "../domain/worker-truth.js";
import type { ThreadTranscriptReader } from "./persistence-ports.js";
import type { SessionInstructionPort, LaunchAdmission } from "./session/session-ports.js";
import { InstructionRefusedError } from "./session/session-registry-ports.js";
import type { WorkerTurnTranscriptPort } from "./session/worker-turn-ports.js";
import type { StrigoiSuccessionTurns } from "./strigoi-ports.js";
import { nativeTurnIdentity } from "./session/worker-turn-native-state.js";

/** Native instruction/semantic-receipt adapter. No terminal scrape can establish adoption. */
export class StrigoiTurns implements StrigoiSuccessionTurns {
  constructor(private readonly registry: Pick<SessionInstructionPort, "get" | "submitInstruction"> & {
    workerTruth(id: string): WorkerTruth; readyForInstruction?(id: string): Promise<boolean> },
    private readonly transcripts: ThreadTranscriptReader & WorkerTurnTranscriptPort,
    private readonly prompt: (kind: "checkpoint" | "adoption", identity: StrigoiIdentity, packet?: StrigoiPacketRef) => Promise<string>,
    private readonly archivedEvents?: (sessionId: string) => Promise<ThreadEvent[]>,
    private readonly resolveRecoverySourceMap?: (ref: StrigoiArtifactRef) => Promise<unknown>) {}

  async foregroundActivity(identity: StrigoiIdentity, expected?: {
    nativeSessionId: string; providerTurnId: string; acknowledgedAt: string;
  }) {
    const r = this.registry.get(identity.sessionId);
    // A real operator turn outlives a terminal attachment. Use the bound
    // native turn as evidence and keep ordinary input admission separate.
    if (r.provider !== "codex" || r.generation !== identity.generation || r.executionState !== "active"
      || r.exitCode !== null) return;
    const obs = await this.transcripts.observeProviderTurns?.({ ...nativeTurnIdentity(r), turnNumber: 1, allowFallback: false });
    const a = obs?.nativeActivityEvidence;
    if (!obs?.nativeSourceAvailable || !obs.nativeSessionId || !a?.providerTurnId || a.nativeSessionId !== obs.nativeSessionId
      || !a.occurredAt || !(Date.parse(a.occurredAt) >= Date.parse(r.createdAt))) return;
    const working = a.kind === "task_started" && obs.nativeActivity === "working";
    if (!working && !(obs.nativeActivity === "idle" && ["task_complete","turn_aborted"].includes(a.kind))) return;
    let occurredAt = a.occurredAt;
    let kind: "task_started" | "task_complete" | "turn_aborted" = "task_started";
    if (expected) {
      const target = expected.providerTurnId;
      const aborted = a.providerTurnId === target && a.kind === "turn_aborted";
      if (!target || obs.nativeSessionId !== expected.nativeSessionId ||
        (a.providerTurnId === target && !aborted && a.kind !== "task_complete")) return;
      // The next prompt may have arrived before reconciliation. Only the exact
      // earlier native result, with a known timestamp, can complete recovery.
      const observed = obs.turns.find(t => t.providerTurnId === target);
      const stored = observed ? undefined : (await this.events(identity.sessionId)).find(e =>
        e.kind === "turn" && e.data.semanticTurnId === `codex:${target}`)?.data;
      const data = observed?.data ?? stored;
      const timestamp = observed?.providerOccurredAt ?? stored?.providerOccurredAt;
      if (typeof timestamp !== "string" || (observed?.transport ?? stored?.transport) !== "provider-native"
        || data?.nativeSessionId !== obs.nativeSessionId || data?.nativeTimestampKnown !== true
        || (aborted ? data.outcome !== "cancelled" : data.outcome !== undefined && data.outcome !== "completed")) return;
      const when = Date.parse(timestamp);
      if (!(when >= Date.parse(r.createdAt) && when >= Date.parse(expected.acknowledgedAt)
        && when <= Date.parse(a.occurredAt)) || (a.providerTurnId === target && when !== Date.parse(a.occurredAt))) return;
      occurredAt = timestamp;
      kind = aborted ? "turn_aborted" : "task_complete";
    } else if (!working) return;
    const current = this.registry.get(identity.sessionId);
    if (current.generation !== identity.generation || current.exitCode !== null || current.executionState !== "active"
      || current.provider !== r.provider
      || this.registry.workerTruth(identity.sessionId).modalOpen) return;
    return { kind, occurredAt, nativeSessionId: obs.nativeSessionId,
      providerTurnId: expected?.providerTurnId ?? a.providerTurnId } as const;
  }

  async boundary(identity: StrigoiIdentity): Promise<"safe" | "busy" | "modal" | "unknown"> {
    const record = this.registry.get(identity.sessionId);
    if (record.generation !== identity.generation) return "unknown";
    if (record.attachmentState === "controlled") return "busy";
    if (this.registry.readyForInstruction && !await this.registry.readyForInstruction(identity.sessionId)) {
      return this.registry.workerTruth(identity.sessionId).modalOpen ? "modal" : "unknown";
    }
    if (this.registry.get(identity.sessionId).generation !== identity.generation) return "unknown";
    if (this.registry.get(identity.sessionId).attachmentState === "controlled") return "busy";
    const truth = this.registry.workerTruth(identity.sessionId);
    if (truth.modalOpen) return "modal";
    return truth.state === "idle" ? "safe" : truth.state === "working" || truth.state === "stalled" ? "busy" : "unknown";
  }

  async submit(id: string, identity: StrigoiIdentity, kind: "checkpoint" | "adoption", packet: StrigoiPacketRef | undefined, admit: LaunchAdmission): Promise<void> {
    if (this.registry.get(identity.sessionId).generation !== identity.generation) throw new Error("STRIGOI_STALE_INCARNATION");
    if ((await this.events(identity.sessionId)).some((e) => e.data.instructionId === id)) return;
    const message = await this.prompt(kind, identity, packet);
    // Intent survives a crash before, during or after rendering. Absence of a rendered receipt
    // after this append cannot prove that bytes were not sent. Succession only observes it.
    await this.transcripts.append({ sessionId: identity.sessionId, kind: "instruction", source: "broker", text: message,
      data: { instructionId: id, instructionState: "queued", successionKind: kind, generation: identity.generation } });
    try {
      const result = await this.registry.submitInstruction(identity.sessionId, message, "broker", { successionKind: kind, generation: identity.generation }, id,
        (apply) => admit(async () => apply()));
      if (result.state === "rendered") return;
    } catch (error) {
      // A code/message alone cannot prove refusal: transport or persistence can fail
      // after writing. Only the production pre-write guards carry this evidence.
      if (!(error instanceof InstructionRefusedError)) throw error;
    }
    await this.transcripts.append({ sessionId: identity.sessionId, kind: "instruction", source: "broker",
      data: { instructionId: id, generation: identity.generation, successionOutcome: "terminated", instructionState: "undelivered" } });
  }

  async observe(id: string, identity: StrigoiIdentity): ReturnType<StrigoiSuccessionTurns["observe"]> {
    const events = await this.events(identity.sessionId);
    const intent = events.find((e) => e.data.instructionId === id && e.data.generation === identity.generation);
    if (!intent) return { outcome: "unknown" };
    if (events.some((e) => e.data.instructionId === id && e.data.generation === identity.generation && e.data.successionOutcome === "terminated")) return { outcome: "terminated" };
    const rendered = events.find((e) => e.data.instructionId === id && e.data.generation === identity.generation && e.data.instructionState === "rendered");
    if (!rendered) return { outcome: "unknown" }; // queued or ambiguous is not permission to retype
    const receipt = events.find((e) => e.kind === "turn" && e.data.turnNumber === rendered.data.expectedTurn && e.data.transport === "provider-native");
    if (!receipt) {
      const record = this.registry.get(identity.sessionId);
      if (record.generation !== identity.generation || typeof rendered.data.expectedTurn !== "number") return { outcome: "unknown" };
      const native = await this.transcripts.observeProviderTurns?.({ ...nativeTurnIdentity(record),
        turnNumber: rendered.data.expectedTurn, allowFallback: false }).catch(() => undefined);
      const at = native?.nativeActivityEvidence?.occurredAt;
      // A current native start/end can justify waiting for the durable semantic receipt. It
      // cannot acknowledge adoption, advance coverage, or authorize another submission.
      const observed = native?.nativeSourceAvailable === true
        && (native.nativeActivity === "working" || native.nativeActivity === "idle")
        && at !== undefined && Date.parse(at) >= Date.parse(rendered.occurredAt)
        && Date.parse(at) >= Date.parse(record.createdAt);
      return { outcome: "unknown", ...(observed ? { nativeTurnObserved: true } : {}) };
    }
    if (receipt.data.outcome === "cancelled") return { outcome: "terminated" };
    let result: unknown;
    try { result = JSON.parse((receipt.text ?? "").trim().replace(/^```(?:json)?\s*\n?|\n?```$/g, "")); }
    catch { return { outcome: "completed" }; } // Core records malformed completion as an explicit hold.
    if (intent.data.successionKind === "checkpoint") {
      return { outcome: "completed", ...(typeof result === "object" && result !== null && "checkpoint" in result && typeof result.checkpoint === "string" ? { checkpoint: result.checkpoint } : {}) };
    }
    const adoption = await parseRecoveryAdoption(result, intent.text ?? "", this.resolveRecoverySourceMap);
    return { outcome: "completed", ...(adoption ? { adoption } : {}) };
  }

  private async events(sessionId: string): Promise<ThreadEvent[]> {
    const archived = await this.archivedEvents?.(sessionId) ?? [];
    const events = new Map(archived.map(event => [event.id, event])); let cursor = 0;
    for (;;) {
      const page = await this.transcripts.read(sessionId, cursor, 100);
      if (page.fragment || page.continuation) throw new Error("STRIGOI_TURN_EVIDENCE_REQUIRES_PAGED_READER");
      // Archived originals take precedence over storage-elided transcript previews.
      for (const event of page.events) if (!events.has(event.id)) events.set(event.id, event);
      if (page.nextCursor <= cursor || page.events.length === 0) return [...events.values()].sort((a, b) => a.cursor - b.cursor);
      cursor = page.nextCursor;
    }
  }
}
