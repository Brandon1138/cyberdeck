import { UNREGISTERED_SECTION_KEY } from "./constants.js";
import { conversationPreview } from "../../domain/conversation-preview.js";
import type { FleetReplyWatermark, FleetVisitPreferences } from "../../domain/fleet-preferences.js";
import type { FleetSnapshot, FleetState, FleetThread, FolderDisposition } from "./state.js";
import { groupThreads } from "./list-groups.js";
import { reconcileLifecycleWatermarks } from "./lifecycle-state.js";
export { isLiveThread } from "./runtime-presence.js";
import { isLiveThread } from "./runtime-presence.js";

export function restoreVisitPreferences(state: FleetState, snapshot: FleetSnapshot, preferences: FleetVisitPreferences, folders: Readonly<Record<string, FolderDisposition>>): FleetState {
  const view = preferences.view ?? "live";
  return reconcileLifecycleWatermarks({ ...state, listView: view, replyWatermarks: preferences.replies,
    ...(preferences.lifecycleInitialized === true ? { lifecycleInitialized: true, lifecycleWatermarks: preferences.lifecycle ?? {} } : {}),
    historyViewCollapsedCwds: Object.entries(folders).filter(([, disposition]) => disposition.historyExpanded === false).map(([cwd]) => cwd),
    focusedViewControl: state.focusedViewControl === undefined ? undefined : view,
  }, snapshot);
}

// Compact deltas preserve unchanged record identities. Check the source text too for
// callers which update a legacy record in place. Never retain a discarded generation.
const previews = new WeakMap<FleetThread["record"], { source: string | undefined; text: string | null }>();

export function assistantPreview(thread: FleetThread): string | null {
  if (thread.record.latestPreviewKind === "prompt" || thread.record.latestPreviewKind === "none") return null;
  const source = thread.record.latestPreview;
  const cached = previews.get(thread.record);
  if (cached && cached.source === source) return cached.text;
  const preview = conversationPreview({ storedPreview: source });
  const text = preview.kind === "assistant" ? preview.text : null;
  previews.set(thread.record, { source, text });
  return text;
}

/**
 * latestPreview can contain a legacy prompt/replay fallback. Require native assistant turn evidence
 * before advertising a reply. meaningfulUpdatedAt includes prompts and lifecycle changes; it is
 * only a sorting hint after BOTH content and canonical turn evidence advance.
 */
export function reconcileReplyWatermarks(state: FleetState, snapshot: FleetSnapshot): FleetState {
  let replies = state.replyWatermarks ?? {};
  let changed = false;
  for (const thread of snapshot.threads) {
    const id = thread.record.id;
    const previous = replies[id];
    const turns = thread.workerTruth?.canonicalTurns ?? 0;
    const generation = thread.record.generation;
    let next: FleetReplyWatermark | undefined;
    if (previous === undefined) {
      // First sight is a baseline, never a claim that historical prose is new.
      const currentPreview = assistantPreview(thread);
      next = { seen: currentPreview, latest: currentPreview, canonicalTurns: turns, seenCanonicalTurns: turns,
        ...(generation === undefined ? {} : { generation, seenGeneration: generation }) };
    } else {
      // Check cheap evidence first. A refreshed historical record need not have its
      // entire preview classified again just because another field was updated.
      if (turns === 0 || thread.record.latestPreviewKind !== "assistant") continue;
      const generationChange = generation === undefined || previous.generation === undefined
        ? 0 : generation - previous.generation;
      if (generationChange < 0 || generationChange === 0 && turns <= previous.canonicalTurns) continue;
      const preview = assistantPreview(thread);
      if (preview === null) continue;
      // The first trusted capture after a cold native ledger restore is a baseline.
      if (previous.canonicalTurns === 0 && previous.latest !== null && previous.latest === previous.seen) {
        next = { seen: preview, latest: preview, canonicalTurns: turns, seenCanonicalTurns: turns,
          ...(generation === undefined ? {} : { generation, seenGeneration: generation }) };
      } else if (preview !== previous.latest) next = {
        ...previous,
        seenCanonicalTurns: previous.seenCanonicalTurns ?? previous.canonicalTurns,
        ...(previous.seenGeneration === undefined && previous.generation !== undefined ? { seenGeneration: previous.generation } : {}),
        latest: preview,
        canonicalTurns: turns,
        ...(generation === undefined ? {} : { generation }),
        ...(thread.record.meaningfulUpdatedAt === undefined ? {} : { updatedAt: thread.record.meaningfulUpdatedAt }),
      };
    }
    if (next !== undefined) {
      if (!changed) replies = { ...replies };
      changed = true;
      (replies as Record<string, FleetReplyWatermark>)[id] = next;
    }
  }
  return changed ? { ...state, replyWatermarks: replies } : state;
}

export function isUnreadThread(state: FleetState, sessionId: string): boolean {
  const watermark = state.replyWatermarks?.[sessionId];
  return watermark !== undefined && watermark.latest !== null && (watermark.latest !== watermark.seen
    || watermark.canonicalTurns > (watermark.seenCanonicalTurns ?? watermark.canonicalTurns)
    || (watermark.generation ?? 0) > (watermark.seenGeneration ?? watermark.generation ?? 0));
}

export function markThreadRead(state: FleetState, sessionId: string): FleetState {
  const watermark = state.replyWatermarks?.[sessionId];
  if (watermark === undefined || !isUnreadThread(state, sessionId)) return state;
  return {
    ...state,
    replyWatermarks: { ...state.replyWatermarks, [sessionId]: { ...watermark, seen: watermark.latest,
      seenCanonicalTurns: watermark.canonicalTurns, ...(watermark.generation === undefined ? {} : { seenGeneration: watermark.generation }) } },
  };
}

export function unreadThreads(snapshot: FleetSnapshot, state: FleetState): FleetThread[] {
  return snapshot.threads.filter(({ record }) => isUnreadThread(state, record.id)).sort((left, right) => {
    const leftAt = state.replyWatermarks?.[left.record.id]?.updatedAt ?? "";
    const rightAt = state.replyWatermarks?.[right.record.id]?.updatedAt ?? "";
    return rightAt.localeCompare(leftAt) || left.record.id.localeCompare(right.record.id);
  });
}

/** Restore explicit project folds while keeping unregistered live work visible by default. */
export function restoreFolderDispositions(state: FleetState, snapshot: FleetSnapshot, dispositions: Readonly<Record<string, FolderDisposition>>): FleetState {
  const keys = Object.entries(dispositions);
  const collapsed = keys.filter(([, disposition]) => disposition.collapsed).map(([key]) => key);
  const unregisteredHasLiveRows = groupThreads(snapshot).find(({ cwd }) => cwd === UNREGISTERED_SECTION_KEY)?.threads.some(isLiveThread) === true;
  return {
    ...state,
    collapsedCwds: dispositions[UNREGISTERED_SECTION_KEY] === undefined
      ? [...collapsed, ...(unregisteredHasLiveRows ? [] : [UNREGISTERED_SECTION_KEY])]
      : collapsed,
    openFolderCwds: keys.filter(([, disposition]) => !disposition.collapsed).map(([key]) => key),
    expandedCwds: keys.filter(([, disposition]) => disposition.expanded).map(([key]) => key),
    expandedHistoryCwds: keys.filter(([, disposition]) => disposition.liveHistoryExpanded === true).map(([key]) => key),
  };
}
