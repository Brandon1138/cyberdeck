import { setTimeout as delay } from "node:timers/promises";
import { RegistryError, type RuntimeSession } from "./session-registry-ports.js";

export function guardUnattended(runtime: RuntimeSession, generation: number, current: () => RuntimeSession) {
  const handle = runtime.sessionRuntime;
  return (): boolean => {
    const { record } = runtime;
    if (current() !== runtime || !handle || runtime.sessionRuntime !== handle || runtime.stopRequested ||
        record.executionState !== "active" || record.generation !== generation) {
      throw new RegistryError("SESSION_NOT_ACTIVE", "Session generation changed");
    }
    if (runtime.controller || record.attachmentState === "controlled") {
      throw new RegistryError("NOT_SESSION_CONTROLLER", "Another client controls this session");
    }
    const input = runtime.turns.unattendedInput();
    if (input === "blocked" || record.attentionState === "needs-input") {
      throw new RegistryError("SESSION_BUSY", "A provider prompt requires review");
    }
    return input === "ready";
  };
}

// Codex remote and AGY can redraw the composer during initialization. Never
// replay after a write. Only wait here, before transcript or PTY mutation.
export async function waitForUnattended(runtime: RuntimeSession, ready: () => boolean): Promise<void> {
  const provider = runtime.record.provider;
  const cold = provider === "antigravity" && runtime.turns.completedTurns === 0;
  const deadline = performance.now() + (provider === "codex" || cold ? 30_000 : 10_000);
  let stable: number | undefined;
  for (;;) {
    if (ready()) {
      stable ??= performance.now();
      if ((provider !== "antigravity" && provider !== "codex") || performance.now() - stable >= 500) return;
    } else stable = undefined;
    if (performance.now() >= deadline) throw new RegistryError("SESSION_BUSY", "No stable provider input field");
    await delay(100);
  }
}
