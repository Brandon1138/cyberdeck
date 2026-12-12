import { isDeepStrictEqual } from "node:util";
import { FleetVisitPreferencesSchema, type FleetReplyWatermark, type FleetVisitPreferences, type FleetLifecycleWatermark } from "../../domain/fleet-preferences.js";
import type { FleetState, FleetTransport } from "./state.js";

export async function loadVisitPreferences(client: FleetTransport): Promise<FleetVisitPreferences | undefined> {
  try {
    return FleetVisitPreferencesSchema.parse(await client.request("fleet.visit", {}));
  } catch { /* Older brokers keep a visit-local baseline; no inferred historical unread. */ }
}

/** Persist only changed watermarks, preserving visit-local state with older brokers. */
export function createVisitPreferenceSaver(
  client: FleetTransport | (() => FleetTransport),
  initial: FleetVisitPreferences | undefined,
  onError: (message: string) => void,
): (state: FleetState) => Promise<void> {
  let savedVisit = initial;
  // Both maps are copy-on-write. Only memoize inputs known to match acknowledged state.
  let savedReplies = initial?.replies;
  let savedLifecycle = initial?.lifecycle;
  let failedSave: { client: FleetTransport; payload: string } | undefined;
  return async (state) => {
    if (savedVisit === undefined) return;
    const replies: Record<string, FleetReplyWatermark> = {};
    if (state.replyWatermarks !== savedReplies) for (const [id, watermark] of Object.entries(state.replyWatermarks ?? {})) {
      if (!isDeepStrictEqual(savedVisit.replies[id], watermark)) replies[id] = watermark;
    }
    const lifecycle: Record<string, FleetLifecycleWatermark> = {};
    // An old broker cannot persist lifecycle watermarks; keep notices visit-local there.
    const supportsLifecycle = savedVisit.lifecycle !== undefined;
    if (supportsLifecycle && state.lifecycleWatermarks !== savedLifecycle) for (const [id, watermark] of Object.entries(state.lifecycleWatermarks ?? {})) {
      if (!isDeepStrictEqual(savedVisit.lifecycle?.[id], watermark)) lifecycle[id] = watermark;
    }
    const view = state.listView ?? "live";
    if (Object.keys(replies).length === 0 && savedVisit.view === view && Object.keys(lifecycle).length === 0
      && (!supportsLifecycle || savedVisit.lifecycleInitialized === state.lifecycleInitialized)) {
      savedReplies = state.replyWatermarks;
      savedLifecycle = state.lifecycleWatermarks;
      return;
    }
    const change = { view, replies, ...(supportsLifecycle ? { lifecycle, lifecycleInitialized: state.lifecycleInitialized } : {}) };
    const transport = typeof client === "function" ? client() : client;
    if (failedSave?.client === transport && failedSave.payload === JSON.stringify(change)) return;
    try {
      await transport.request("fleet.visit.set", change);
      failedSave = undefined;
      savedReplies = state.replyWatermarks;
      savedLifecycle = state.lifecycleWatermarks;
      savedVisit = { ...change, replies: { ...savedVisit.replies, ...replies },
        ...(supportsLifecycle ? { lifecycle: { ...savedVisit.lifecycle, ...lifecycle } } : {}) };
    } catch (error) {
      onError(`Could not save Fleet read/view state: ${error instanceof Error ? error.message : String(error)}`);
      // Retry changed intent or a replacement connection, without retrying an identical failed append each repaint.
      failedSave = { client: transport, payload: JSON.stringify(change) };
    }
  };
}
