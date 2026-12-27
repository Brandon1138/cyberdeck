import { prepared } from "./frame-cache.js";
import { activityLabel } from "./activity.js";
import { inferredProjectRoot } from "./list-groups.js";
import { isLiveThread, threadRuntimePresence } from "./runtime-presence.js";
import type { FleetSnapshot, FleetThread } from "./state.js";

export const FLEET_ORCS_KEY = "/@fleet-orchestrators";
export const OTHER_WORKERS_KEY = "/@standalone-workers";
export const workerTreeKey = (id: string) => `/@session/${id}`;

export interface SessionNode {
  thread: FleetThread;
  children: SessionNode[];
  /** All descendants, once each, for disclosure counts and attention rollups. */
  members: FleetThread[];
}
export interface SessionGroup { key: string; label: string; nodes: SessionNode[] }

export function visibleInLive(thread: FleetThread): boolean {
  return isLiveThread(thread) || (thread.strigoi?.canonical === true && thread.strigoi.desired === "enabled");
}

function groupKey(thread: FleetThread, projects: ReadonlySet<string>): string {
  if (thread.strigoi?.canonical) return FLEET_ORCS_KEY;
  const { record } = thread;
  const orc = record.kind === "orchestrator";
  const fallback = orc ? FLEET_ORCS_KEY : OTHER_WORKERS_KEY;
  if (record.projectRoot !== undefined) return record.projectRoot ?? fallback;
  if (orc && record.orchestratorScope === "fleet") return FLEET_ORCS_KEY;
  return inferredProjectRoot(thread, projects) ?? fallback;
}

/** Only recorded native edges and current lease holders establish parentage. */
export function sessionTree(snapshot: FleetSnapshot, liveOnly = false, stopId?: string): SessionGroup[] {
  return prepared([snapshot, "sessionTree", liveOnly, stopId], () => {
    // Keep only the focused Ctrl+X target in its usual place for the delete
    // confirmation. Its actual runtime status and the live counts stay unchanged.
    const threads = liveOnly ? snapshot.threads.filter(t => t.record.id === stopId || visibleInLive(t)) : snapshot.threads;
    const nodes = new Map(threads.map(thread => [thread.record.id, { thread, children: [], members: [] } as SessionNode]));
    const controllers = new Map(threads.filter(t => t.record.kind === "orchestrator" && t.controllerId)
      .map(t => [t.controllerId!, t.record.id]));
    const parents = new Map<string, string>();
    for (const thread of threads) {
      if (thread.record.kind === "orchestrator") continue;
      const native = thread.nativeAgent;
      const holder = thread.coordination?.currentController;
      const parent = holder ? controllers.get(holder.controllerId)
        : native && (nodes.has(native.parentThreadId) ? native.parentThreadId : native.rootSessionId);
      if (parent && parent !== thread.record.id && nodes.has(parent)) parents.set(thread.record.id, parent);
    }
    // Corrupt or incomplete edges must not strand a worker or recurse forever.
    for (const id of parents.keys()) {
      const seen = new Set([id]);
      let parent = parents.get(id);
      while (parent !== undefined) {
        if (seen.has(parent)) { parents.delete(id); break; }
        seen.add(parent); parent = parents.get(parent);
      }
    }
    const groups = new Map<string, SessionGroup>([[FLEET_ORCS_KEY, {
      key: FLEET_ORCS_KEY, label: "Fleet Orcs", nodes: [],
    }]]);
    // Explicit placements can create extra groups, but cannot register roots for later rows.
    const projects = new Set(snapshot.projects);
    for (const root of projects) groups.set(root, { key: root, label: root, nodes: [] });
    for (const [id, node] of nodes) {
      const parent = parents.get(id);
      if (parent !== undefined) { nodes.get(parent)!.children.push(node); continue; }
      const key = groupKey(node.thread, projects);
      if (!groups.has(key)) groups.set(key, { key, label: key === OTHER_WORKERS_KEY ? "Standalone / Unattributed workers" : key, nodes: [] });
      groups.get(key)!.nodes.push(node);
    }
    const ordered = (entries: SessionNode[]): void => {
      entries.sort((a, b) => Number(b.thread.record.kind === "orchestrator") - Number(a.thread.record.kind === "orchestrator")
        || Number(b.thread.record.pinned === true) - Number(a.thread.record.pinned === true)
        || (a.thread.record.displayOrder ?? Number.MAX_SAFE_INTEGER) - (b.thread.record.displayOrder ?? Number.MAX_SAFE_INTEGER)
        || a.thread.record.createdAt.localeCompare(b.thread.record.createdAt) || a.thread.record.id.localeCompare(b.thread.record.id));
      for (const node of entries) {
        ordered(node.children);
        node.members = [node.thread, ...node.children.flatMap(child => child.members)];
      }
    };
    for (const group of groups.values()) ordered(group.nodes);
    return [...groups.values()].sort((a, b) => a.key === FLEET_ORCS_KEY ? -1 : b.key === FLEET_ORCS_KEY ? 1
      : a.key === OTHER_WORKERS_KEY ? 1 : b.key === OTHER_WORKERS_KEY ? -1 : a.key.localeCompare(b.key));
  });
}

export function activitySummary(threads: readonly FleetThread[]): string {
  const current = threads.filter(t => threadRuntimePresence(t) !== "absent" && t.workerTruth?.terminal !== true);
  const working = current.filter(t => t.workerTruth?.state === "working").length;
  const quiet = current.filter(t => activityLabel(t.workerTruth) === "Quiet").length;
  const blocked = current.filter(t => {
    const label = activityLabel(t.workerTruth);
    if (label) return label === "Message held";
    return ["blocked-modal", "blocked-composer", "stalled", "provider-limit", "errored", "failed"]
      .includes(t.workerTruth?.state ?? "");
  }).length;
  return [working ? `${working} working` : "", quiet ? `${quiet} quiet` : "",
    blocked ? `${blocked} needs attention` : ""].filter(Boolean).join(" · ");
}
