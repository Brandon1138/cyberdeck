import type { SessionRecord } from "../../domain/session.js";
import type { TranscriptLike } from "./session-registry-ports.js";
import type { WorkerTurnLedger, WorkerTurnObservation } from "./worker-turn-ports.js";
import { nativeTurnIdentity } from "./worker-turn-native-state.js";

export interface InitialInstructionRecovery {
  completed: boolean;
  cancelled?: boolean;
  unavailable?: string;
  /** An occupied or evicted ordinal cannot be armed again on restart. */
  retired?: boolean;
}

export function managedPeer(record: SessionRecord): boolean {
  return record.kind === "orchestrator" && (record.provider === "antigravity" || record.provider === "grok");
}

/** Negative target receipts remain negative even when later native turns raise the count. */
export function initialInstructionReceipt(ledger: WorkerTurnLedger, record?: SessionRecord): InitialInstructionRecovery {
  if (record && managedPeer(record)) {
    const first = ledger.turns.find(turn => turn.data?.turnNumber === 1);
    const d = first?.data;
    if (first && d && "sessionId" in first && first.sessionId === record.id
      && d.provider === record.provider && d.instructionId === record.initialInstructionId) {
      if (d.outcome === "cancelled") return { completed: false, cancelled: true };
      if (d.transport === "provider-native" && d.generation === 1 && typeof d.nativeSessionId === "string" && d.nativeSessionId
        && typeof d.nativeActivityId === "string" && d.nativeActivityId.startsWith(d.nativeSessionId + ":")
        && d.semanticTurnId === record.provider + ":" + d.nativeActivityId) return { completed: true };
    }
    if (ledger.completedTurns > 0) return { completed: false, retired: true, ...(ledger.completedTurns > 64
      ? {} : { unavailable: "The first turn does not identify this launch instruction" }) };
    return { completed: false };
  }
  if (ledger.turns.some(turn => turn.data?.turnNumber === 1 && turn.data.outcome === "cancelled")) {
    return { completed: false, cancelled: true };
  }
  return { completed: ledger.canonicalTurns >= 1 };
}

/** Reconcile the crash window between native completion and the broker's durable turn commit. */
export async function recoverInitialInstruction(record: SessionRecord, transcripts?: TranscriptLike): Promise<InitialInstructionRecovery> {
  if (record.initialInstructionId === undefined || transcripts?.readCompletionLedger === undefined) return { completed: false };
  const ledger = await transcripts.readCompletionLedger(record.id);
  const receipt = initialInstructionReceipt(ledger, record);
  if (receipt.completed || receipt.cancelled || receipt.retired) return receipt;
  if (transcripts.observeProviderTurns === undefined || transcripts.commitProviderTurns === undefined) return { completed: false };
  let observation: WorkerTurnObservation;
  try {
    observation = await transcripts.observeProviderTurns({
      ...nativeTurnIdentity(record), turnNumber: ledger.completedTurns + 1, allowFallback: false,
    });
  } catch {
    // A changing or unavailable provider log must not stop unrelated threads recovering. Do not
    // turn absence of readable evidence into an unconsumed receipt or echo private parser input.
    return { completed: false, unavailable: "Native first-turn evidence could not be read; resume or restart to retry without resending the brief" };
  }
  const first = observation.turns[0];
  if ((record.provider === "codex" && observation.nativeSourceAvailable === false)
      || (managedPeer(record) && (observation.sessionId !== record.id || observation.provider !== record.provider
        || observation.turnNumber !== 1 || observation.nativeSourceAvailable !== true || observation.turns.length !== 1
        || first?.transport !== "provider-native" || first.data?.generation !== 1
        || first.data.instructionId !== record.initialInstructionId))) {
    return { completed: false, unavailable: "Exact native first-turn identity is unavailable; resume or restart to retry without resending the brief" };
  }
  const native = observation.turns.filter(({ transport }) => transport === "provider-native");
  if (native.length === 0) return { completed: false };
  // Broker ledger and commit failures remain authoritative failures, outside the native-read catch.
  await transcripts.commitProviderTurns({ ...observation, turns: native });
  return initialInstructionReceipt(await transcripts.readCompletionLedger(record.id), record);
}
