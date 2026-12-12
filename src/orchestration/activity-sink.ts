import type { ActivityInput, AgentActivity } from "../domain/agent-activity.js";
import type { AgentActivityPort } from "./agent-activity-port.js";

export interface ActivitySinkPort { record(event: AgentActivity): void; health(): unknown }
export type ActivityWrite = { inserted: true; event: AgentActivity } | { inserted: false; event?: AgentActivity };

/** Optional capabilities of the durable recorder. A projection need not fetch a duplicate payload. */
export interface ProjectionRecorder extends AgentActivityPort {
  capture?(input: ActivityInput, skipExisting: boolean): Promise<ActivityWrite>;
  noteGap?(source?: string): Promise<void>;
  restoreProjection?(): Promise<{ prefix: string | undefined; generation: number }>;
  saveProjection?(prefix: string, generation: number): Promise<boolean>;
}

/** Only acknowledged, newly inserted local records flow downstream. */
export function withActivitySink(local: ProjectionRecorder, sink?: ActivitySinkPort): ProjectionRecorder {
  async function capture(input: ActivityInput, skipExisting: boolean): Promise<ActivityWrite> {
    const result = local.capture ? await local.capture(input, skipExisting)
      : { inserted: true as const, event: await local.append(input) };
    if (result.inserted) {
      try { sink?.record(result.event); } catch { /* sink health is separate from local capture */ }
    }
    return result;
  }
  return {
    ...(local.pin ? { pin: local.pin.bind(local) } : {}),
    ...(local.readSession ? { readSession: local.readSession.bind(local) } : {}),
    ...(local.noteGap ? { noteGap: local.noteGap.bind(local) } : {}),
    ...(local.close ? { close: local.close.bind(local) } : {}),
    ...(local.restoreProjection ? { restoreProjection: local.restoreProjection.bind(local) } : {}),
    ...(local.saveProjection ? { saveProjection: local.saveProjection.bind(local) } : {}),
    read: local.read.bind(local), health: local.health.bind(local), capture,
    append: async (input) => (await capture(input, false)).event!,
  };
}
