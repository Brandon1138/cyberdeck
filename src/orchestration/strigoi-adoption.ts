import { isDeepStrictEqual } from "node:util";
import type { StrigoiState, StrigoiTransition } from "../domain/strigoi.js";
import type { StrigoiSuccessionOptions } from "./strigoi-succession-options.js";

type Recovery = Pick<StrigoiSuccessionOptions, "repository" | "turns" | "delivery">;
type Proof = NonNullable<StrigoiTransition["foregroundAdoption"]>;

async function foregroundReceipt(s: StrigoiState, o: Recovery): Promise<boolean> {
  const t = s.transition, f = t?.foregroundAdoption;
  if (!f || !t.successor || t.adoptionTurn || t.reason !== "runtime-recovery" || s.desired !== "enabled"
    || t.successor.sessionId !== s.activeBinding?.sessionId || t.successor.generation !== s.activeGeneration
    || t.successor.incarnation !== s.incarnation || !(Date.parse(f.startedAt) <= Date.parse(f.acknowledgedAt))
    || !s.continuityReceipts?.some(r => r.mutationId === f.receiptId && isDeepStrictEqual(r.packet, t.packet)
      && isDeepStrictEqual(r.adoption?.identity, t.successor) && r.adoption?.packetHash === t.packet?.sha256
      && r.adoption?.coverageId === t.packet?.coverageId)) return false;
  await o.repository.confirmMutation(f.receiptId);
  return true;
}

/** Recheck durable proof on startup, including after a crash during reconciliation. */
export async function confirmedForeground(s: StrigoiState, o: Recovery): Promise<boolean> {
  const f=s.transition?.foregroundAdoption;
  return !!f?.completedAt && Date.parse(f.completedAt) >= Date.parse(f.acknowledgedAt) && foregroundReceipt(s,o);
}

/** Only an exact foreground completion or outstanding durable demand can move a
 * passive recovery forward. The caller commits the decision at the observed revision. */
export async function recoveryDecision(s: StrigoiState, o: Recovery): Promise<
  "unknown" | "defer" | "recheck" | "submit" | "passive" | "cancelled" | Proof
> {
  const t = s.transition!;
  const proof=t.foregroundAdoption;
  if (proof) {
    const outcome=await o.turns.foregroundActivity?.(t.successor!,proof).catch(() => undefined);
    if ((outcome?.kind === "task_complete" || outcome?.kind === "turn_aborted") && outcome.providerTurnId === proof.providerTurnId
      && outcome.nativeSessionId === proof.nativeSessionId && Date.parse(outcome.occurredAt) >= Date.parse(proof.acknowledgedAt)
      && await foregroundReceipt(s,o)) {
      return outcome.kind === "turn_aborted" ? "cancelled" : { ...proof, completedAt: outcome.occurredAt };
    }
    // A queued message may arrive before the native result is visible. An
    // idle terminal is not evidence that a second adoption prompt is safe.
    return "passive";
  }
  if (!o.delivery?.needsAdoption) return "unknown";
  if (!await o.delivery.needsAdoption(t.successor!,t.packet!)) return t.adoptionDeferred ? "passive" : "defer";
  return t.adoptionDeferred ? "recheck" : "submit";
}
