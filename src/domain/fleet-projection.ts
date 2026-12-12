import type { SessionRecord } from "./session.js";
import type { LeaseState } from "./worker-coordination.js";
import type { WorkerTruth } from "./worker-truth.js";
import type { SessionRuntimePresence } from "./session-runtime-presence.js";

export interface FleetWorkerCoordinationView {
  sessionId: string;
  subjectId: string;
  origin: {
    creatorControllerId: string;
    creatorSessionId?: string;
    taskId: string;
    waveId?: string;
    threadId: string;
    createdAt: string;
  };
  currentController?: {
    controllerId: string;
    familyId: string;
    scope: string;
  };
  leaseHealth: LeaseState;
  orphaned: boolean;
  adoptable: boolean;
}

/**
 * The durable controller family each bound orchestrator session speaks for.
 *
 * This is the other half of a worker's `currentController`: Fleet joins the two to say which
 * row on the roster owns which worker row. Sessions are named rather than bindings because a
 * rebound scope moves the identity onto the new session, and a session only appears while it is
 * the one its family's binding points at.
 */
export interface FleetOrchestratorOwnershipView {
  sessionId: string;
  controllerId: string;
  /** The orchestrator that created this peer through cyberdeck_orchestrator_create, when recorded. */
  createdBy?: { sessionId: string };
}


export const NATIVE_DISCOVERY_PENDING = "Native worker discovery pending";

/** Display data only. Full launch details remain available through session.get. */
export interface FleetProjectionSnapshot {
  currentLayout?: "sessions";
  nativeAgentNotice?: string;
  projectionNotice?: string;
  threads: Array<{
    record: SessionRecord;
    strigoi?: import("./strigoi.js").StrigoiFleetView;
    /** Current broker observation, separate from persisted lifecycle and task outcome. */
    workerTruth?: WorkerTruth;
    runtimePresence?: SessionRuntimePresence;
    coordination?: FleetWorkerCoordinationView;
    controllerId?: string;
    createdBy?: { sessionId: string };
    nativeAgent?: { threadId: string; parentThreadId: string; parentName: string; rootSessionId: string; rootGeneration?: number };
  }>;
  projects?: readonly string[];
}
/** Remaining time to the broker's next authoritative check, independent of display version. */
export type FleetProjectionReply = { validateInMs?: number } & (
  | { kind: "full"; version: string; snapshot: FleetProjectionSnapshot }
  | { kind: "delta"; version: string; baseVersion: string; upsert: FleetProjectionSnapshot["threads"]; remove: string[]; order?: string[]; projects?: readonly string[]; currentLayout?: "sessions"; nativeAgentNotice?: string | null }
  | { kind: "unchanged"; version: string }
);
