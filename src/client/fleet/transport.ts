import { strigoiFleetView } from "../../domain/strigoi-view.js";
import { StrigoiStateSchema } from "../../domain/strigoi.js";
import { z } from "zod";
import type { FleetOrchestratorOwnershipView, FleetWorkerCoordinationView, } from "../../broker/worker-coordination-view.js";
import type { SessionRecord } from "../../domain/session.js";
import { DEFAULT_PERMISSION_POLICIES, UNQUERIED_WORKER_MODELS } from "./constants.js";
import { orderedThreads } from "./list-rows.js";
import { reconcileReplyWatermarks } from "./visit-state.js";
import { reconcileLifecycleWatermarks } from "./lifecycle-state.js";
import { isLiveThread } from "./runtime-presence.js";
import { activityLabel } from "./activity.js";
import { FleetSnapshot, FleetState, FleetThread, FleetTransport, StartFleetAction, ThreadStatus } from "./state.js";

// Optional display data crosses a versioned RPC boundary. A missing or malformed reply
// must not hide ordinary rows, invent resident identity, or supply provider activity truth.
const ResidentDisplayInspection = z.object({
  state: StrigoiStateSchema,
  readiness: z.enum(["passive", "held", "unconfigured", "ready"]),
  adoption: z.enum(["not-required", "pending", "acknowledged"]),
});

export async function collectFleetSnapshot(client: FleetTransport): Promise<FleetSnapshot> {
  const sessions = await client.request<SessionRecord[]>("session.list", {});
  const coordination = await client.request<FleetWorkerCoordinationView[]>(
    "fleet.workerCoordination",
    {},
  ).catch(() => []);
  const coordinationBySession = new Map(
    coordination.map((entry) => [entry.sessionId, entry] as const),
  );
  // An orc's controller identity comes from its binding, which the coordination projection does
  // not carry. A broker too old to answer leaves every orc sigil-less rather than failing the
  // snapshot: no sigils at all is a legible fleet, half of them is not.
  const orchestratorOwnership = new Map(
    (await client.request<FleetOrchestratorOwnershipView[]>("fleet.orchestratorOwnership", {})
      .catch(() => []))
      .map((entry) => [entry.sessionId, entry] as const),
  );
  // Undefined rather than empty when the broker has no registry: an empty list is an answer, and
  // grouping every thread under "Unregistered" is the wrong answer to a question nobody asked.
  const projects = await client.request<string[]>("fleet.projects", {})
    .then((roots) => roots as readonly string[] | undefined, () => undefined);
  const inspection = ResidentDisplayInspection.safeParse(await client.request<unknown>("strigoi.inspect", {}).catch(() => undefined));
  const resident = inspection.success ? inspection.data : undefined;
  const threads = sessions.map((record): FleetThread => {
    const workerCoordination = coordinationBySession.get(record.id);
    const ownership = orchestratorOwnership.get(record.id);
    return {
      record: { ...record, ...(resident?.state.activeBinding?.sessionId === record.id ? { name: `Strigoi #${resident.state.incarnation}` } : {}) },
      ...(resident && strigoiFleetView(resident, record.id) ? { strigoi: strigoiFleetView(resident, record.id)! } : {}),
      ...(workerCoordination === undefined ? {} : { coordination: workerCoordination }),
      ...(ownership === undefined ? {} : { controllerId: ownership.controllerId }),
      ...(ownership?.createdBy === undefined ? {} : { createdBy: ownership.createdBy }),
    };
  });
  return {
    threads,
    ...(projects === undefined ? {} : { projects }),
  };
}

export function createFleetState(snapshot: FleetSnapshot, fallbackCwd = process.cwd()): FleetState {
  return reconcileLifecycleWatermarks(reconcileReplyWatermarks({
    selectedSessionId: orderedThreads(snapshot).find(isLiveThread)?.record.id,
    focusedViewControl: snapshot.threads.length === 0 ? "live" : undefined,
    threadListScrollOffset: 0,
    fallbackCwd,
    draft: "",
    launchProfiles: {},
    workerModels: UNQUERIED_WORKER_MODELS,
    permissionPolicies: { ...DEFAULT_PERMISSION_POLICIES },
    nvimLayoutEnabled: true,
    view: "fleet",
    listView: "live",
  }, snapshot), snapshot);
}

export function threadStatus(thread: FleetThread): ThreadStatus {
  if (thread.workerTruth !== undefined) {
    // Scout completion is a separately verified structured outcome, never inferred from idle
    // or process exit. Current fault/stop/uncertainty still wins over an old successful report.
    if ((thread.workerTruth.state === "idle" || thread.workerTruth.state === "exited")
      && thread.workerTruth.taskOutcome === "succeeded") return "Done";
    const activity = activityLabel(thread.workerTruth);
    if (activity) return activity;
    if (thread.record.provider === "cursor" && thread.workerTruth.state === "unknown") return "Unconfirmed";
    return TRUTH_STATUS[thread.workerTruth.state] ?? "Unavailable";
  }
  // Legacy records describe process lifecycle, not current provider activity. Persisted turn
  // attention can survive a restart and cannot prove current work, readiness, or task success.
  if (thread.record.termination !== undefined) {
    return thread.record.termination.kind === "provider-fault" ? "Failed" : "Provider limit";
  }
  switch (thread.record.executionState) {
    case "starting": return "Starting";
    case "exited": return thread.record.attentionState === "stopped" ? "Stopped"
      : verifiedScoutOutcome(thread.record) ? "Done" : "Exited";
    case "failed": return "Failed";
    // A session that died inside a live process. It reads as Failed rather than as whatever its
    // last terminal frame happened to look like, so nobody is invited to type at it.
    case "errored": return "Failed";
    case "cancelled": return thread.record.attentionState === "interrupted" ? "Interrupted"
      : thread.record.exitCode === null ? "Stopping" : "Stopped";
    case "active": {
      const attention = thread.record.attentionState;
      if (attention === "stopping") return "Stopping";
      if (attention === "stopped") return "Stopped";
      if (attention === "interrupted") return "Interrupted";
      if (attention === "failed") return "Failed";
      return "Unavailable";
    }
  }
}

/** These flags are set by the broker after validating the Scout decision card and canary. */
function verifiedScoutOutcome(record: SessionRecord): boolean {
  return record.scout?.terminalState === "complete"
    && record.scout.reportState === "complete"
    && record.scout.canary.status === "verified";
}

/** Presentation vocabulary only: the broker owns all evidence and state decisions. */
const TRUTH_STATUS: Readonly<Record<string, ThreadStatus>> = {
  starting: "Starting",
  working: "Working",
  "blocked-modal": "Needs you",
  "blocked-composer": "Idle",
  idle: "Idle",
  stalled: "Stalled",
  "provider-limit": "Provider limit",
  errored: "Failed",
  failed: "Failed",
  stopping: "Stopping",
  stopped: "Stopped",
  interrupted: "Interrupted",
  exited: "Exited",
  unknown: "Unavailable",
};

export async function startFleetSession(
  client: FleetTransport,
  action: StartFleetAction,
): Promise<SessionRecord> {
  if (action.permissionLaunch?.application.kind !== "post-launch-command") {
    return client.request<SessionRecord>("session.startWithPrompt", action.request);
  }
  return client.request<SessionRecord>("session.startWithPrompt", {
    ...action.request,
    approvalMode: "auto",
  });
}
