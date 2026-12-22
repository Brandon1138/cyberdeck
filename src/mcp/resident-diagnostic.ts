import type { StrigoiInspection } from "../orchestration/strigoi-ports.js";

/** Only project the current binding. Never return history, prompts, launch arguments or receipt prose. */
export function residentDiagnostic(sessionId: string, inspection?: StrigoiInspection) {
  const unknown = { status: "resident-unknown", resident: { readiness: "unknown" },
    remedy: "Resident readiness is unavailable for this binding. Check the current Strigoi status before dispatch." };
  if (!inspection) return unknown;
  const { state, ownership, readiness, adoption, runtime } = inspection;
  if (state?.activeBinding?.sessionId !== sessionId || runtime?.id !== sessionId ||
      runtime.generation !== state.activeGeneration || state.activeBinding.resident?.incarnation !== state.incarnation) return unknown;
  const t = state.transition;
  const recovering = !!t && !["complete","aborted"].includes(t.phase);
  const controlled = runtime.attachmentState === "controlled";
  const waiting = t?.phase === "adopting" && !t.adoptionTurn;
  const reason = state.hold?.code ?? (state.desired !== "enabled" ? state.desired
    : ownership !== "owned" ? "ownership-unconfirmed"
    : waiting && t.foregroundAdoption ? "foreground-completion-pending"
    : waiting && controlled ? "human-controller"
    : waiting && adoption === "acknowledged" && t.reason === "runtime-recovery" ? "foreground-receipt-required"
    : waiting && t.adoptionDeferred ? "awaiting-resident-input"
    : recovering ? t.phase : readiness === "held" ? "runtime-unavailable" : undefined);
  const packet = t?.packet ?? state.latestPacket;
  const resident = { incarnation: state.incarnation, revision: state.revision, readiness, ownership,
    adoption, phase: t?.phase, controlled, reason, ...(packet && { packet: {
      artifactId: packet.artifactId, sha256: packet.sha256, coverageId: packet.coverageId,
    } }) };
  if (!reason) return { resident };
  const remedy = reason === "human-controller" || reason === "foreground-receipt-required"
    ? (adoption === "acknowledged"
      ? "The existing receipt has no matching foreground turn. Review the current packet again and acknowledge only the sources reviewed, with a new mutation ID. Finish that turn so the broker can reconcile."
      : "Strigoi is attached. Review and acknowledge the current packet in this conversation. The broker must observe that exact native turn complete before reconciliation.")
    : reason === "foreground-completion-pending"
      ? "The interactive receipt is saved. The exact native turn must finish before the broker reconciles ownership. If its result was lost, review the current packet in a fresh turn and acknowledge only reviewed sources with a new mutation ID."
      : reason === "awaiting-resident-input"
        ? "Recovery is passive. Send one message to the logical Strigoi inbox to request delivery."
        : `Resident admission is held (${reason}). Check Strigoi status and wait for reconciliation before retrying. Do not replay an uncertain launch.`;
  return { status: "resident-held", resident, remedy };
}
