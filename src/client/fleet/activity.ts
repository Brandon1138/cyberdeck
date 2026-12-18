import type { WorkerTruth } from "../../domain/worker-truth.js";

type ActivityLabel = "Quiet" | "Input unknown" | "Message held";

/** Present observation gaps without changing the broker's wait or delivery policy. */
export function activityLabel(truth: WorkerTruth | undefined): ActivityLabel | undefined {
  if (!truth || truth.terminal) return undefined;
  if (truth.state === "unknown") {
    if (truth.inputReadiness === "delivery-held") return "Message held";
    if (truth.inputReadiness === "unconfirmed") return "Input unknown";
  }
  if (truth.state !== "stalled") return undefined;
  if (truth.stallKind === "no-progress") return "Quiet";
  // A new Fleet client can connect to an older broker. Match only its two
  // exact diagnostics, never the provider screen text appended to startup.
  const seconds = truth.stalledForSeconds;
  if (truth.stallKind !== undefined || typeof seconds !== "number" || !Number.isFinite(seconds)
    || seconds < 0 || typeof truth.detail !== "string") return undefined;
  if (truth.detail === `No observed turn progress for ${seconds}s; this does not prove a deadlock`) return "Quiet";
  const prefix = `Provider startup needs attention after ${seconds}s: no recognized input surface`;
  if (truth.completedTurns > 0 && (truth.detail === prefix || truth.detail.startsWith(`${prefix}; `))) return "Input unknown";
  return undefined;
}

export function activityDetail(truth: WorkerTruth | undefined): string | undefined {
  if (!truth) return undefined;
  const label = activityLabel(truth);
  if (label === "Quiet" && truth.stalledForSeconds !== undefined) {
    const seconds = truth.stalledForSeconds;
    const age = seconds < 60 ? `${seconds}s` : seconds < 3600 ? `${Math.floor(seconds / 60)}m`
      : `${Math.floor(seconds / 3600)}h ${Math.floor(seconds % 3600 / 60)}m`;
    return `No observed progress for ${age}. The turn may still be running.`;
  }
  if (label === "Input unknown" || label === "Message held") {
    const n = truth.completedTurns;
    const last = `${n} ${n === 1 ? "turn" : "turns"} completed.`;
    return label === "Message held" ? `${last} Waiting for a safe input prompt.`
      : `${last} The next input prompt is unconfirmed.`;
  }
  return truth.detail;
}
