import type { JournalFold } from "./validated-journal.js";
import { AsyncLocalStorage } from "node:async_hooks";
import { realpath } from "node:fs/promises";
import { realpathSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { OrchestratorBindingResetSchema, OrchestratorBindingSchema, STRIGOI_KEY, type OrchestratorBinding } from "../domain/orchestrator.js";

const context = new AsyncLocalStorage<{ key: string; live: boolean }>();
const queues = new Map<string, Promise<void>>();
async function canonical(path: string): Promise<string> {
  try { return await realpath(path); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    const parent = dirname(path);
    if (parent === path) throw error;
    return join(await canonical(parent), basename(path));
  }
}
/** Classify reentry before queue reservation; awaiting here lets readers overtake rearm. */
export function bindingAuthorityHeld(stateDirectory: string): boolean {
  const owner = context.getStore();
  if (!owner?.live) return false;
  const canonicalSync = (path: string): string => {
    try { return realpathSync(path); }
    catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT" || dirname(path) === path) throw error;
      return join(canonicalSync(dirname(path)), basename(path));
    }
  };
  return owner.key === canonicalSync(resolve(stateDirectory));
}
/** Shared by every resident and ordinary binding write in the broker singleton. */
export async function withBindingAuthority<T>(stateDirectory: string, work: () => Promise<T>): Promise<T> {
  const key = await canonical(resolve(stateDirectory));
  // Internal activation/effect transactions may call the ordinary store methods. Only
  // the live owner may reenter; detached callbacks must queue again after it releases.
  const owner = context.getStore();
  if (owner?.live && owner.key === key) return work();
  const operation = (queues.get(key) ?? Promise.resolve()).then(() => {
    const permit = { key, live: true };
    return context.run(permit, async () => {
      try { return await work(); } finally { permit.live = false; }
    });
  });
  const tail = operation.then(() => {}, () => {});
  queues.set(key, tail);
  void tail.then(() => { if (queues.get(key) === tail) queues.delete(key); });
  return operation;
}

export interface BindingProjection {
  latest: Map<string, OrchestratorBinding>;
  keysBySession: Map<string, Set<string>>;
  legacyResident: boolean;
}

/** One replay for ordinary lookups and resident collision checks. Only the latter
 * reject resident rows in the legacy log. They never become ordinary bindings. */
export const bindingProjector: JournalFold<BindingProjection> = {
  initial: () => ({ latest: new Map(), keysBySession: new Map(), legacyResident: false }),
  fold(state, line) {
    if (!line.trim()) return;
    const value: unknown = JSON.parse(line);
    if (typeof value === "object" && value !== null && ("key" in value && value.key === STRIGOI_KEY || "kind" in value && value.kind === "resident")) {
      state.legacyResident = true;
      return;
    }
    const { latest, keysBySession } = state;
    const reset = OrchestratorBindingResetSchema.safeParse(value);
    const change = reset.success ? reset.data : OrchestratorBindingSchema.parse(value);
    const { key } = change;
    const binding = "recordType" in change ? undefined : change;
    const previous = latest.get(key);
    if (previous && previous.sessionId !== binding?.sessionId) {
      const keys = keysBySession.get(previous.sessionId)!;
      keys.delete(key);
      if (!keys.size) keysBySession.delete(previous.sessionId);
    }
    if (!binding) { latest.delete(key); return; }
    latest.set(key, binding);
    const keys = keysBySession.get(binding.sessionId) ?? new Set<string>();
    keys.add(key);
    keysBySession.set(binding.sessionId, keys);
  },
};
