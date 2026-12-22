import * as fs from "node:fs/promises";
import { join } from "node:path";
import { completedResult, hash, matchesResult, pendingResult, prefix, uuid, type ProviderResultTarget } from "../orchestration/provider-transcript.js";
import { directory, inspect, sameQuestion, transcriptPaths } from "../orchestration/antigravity-transcript.js";
import type { WorkerTurnObservation } from "../orchestration/session/worker-turn-ports.js";
import { AntigravityConversationBindingStore } from "./antigravity-conversation-bindings.js";

const missing = (e: unknown) => (e as NodeJS.ErrnoException)?.code === "ENOENT";

/** Legacy terminals without managed turn hooks keep their existing fallback. */
export async function observeAntigravityTurn(root: string, input: ProviderResultTarget,
  completed: number): Promise<WorkerTurnObservation | undefined> {
  const { sessionId, turnNumber } = input;
  const none = pendingResult("antigravity", input);
  const orchestrator = input.orchestratorGeneration !== undefined;
  if (!orchestrator && input.initialInstructionId !== undefined) return none;
  if (!uuid.test(sessionId)) return orchestrator ? none : undefined;
  const dir = directory(root, sessionId);
  try {
    try { await fs.lstat(dir); } catch (e) { return missing(e) && !orchestrator ? undefined : none; }
    if (turnNumber !== completed + 1 || await fs.realpath(dir) !== dir) return none;
    const file = join(dir, `${turnNumber}.json`);
    const p = JSON.parse((await prefix(fs, file, undefined, 16_384)).toString("utf8"));
    const bindings = new AntigravityConversationBindingStore(root);
    const b = await bindings.read(sessionId);
    if (!b || !matchesResult("antigravity", input, p) || b.sessionId !== sessionId || p.sessionId !== sessionId || p.turn !== turnNumber
      || b.nativeSessionId !== p.nativeSessionId || !uuid.test(b.nativeSessionId)
      || b.cwd !== input.cwd || p.cwd !== input.cwd || p.transcriptPath !== b.transcriptPath
      || !transcriptPaths(b.nativeSessionId).some(name => b.transcriptPath.endsWith("/" + name))
      || !Number.isSafeInteger(p.length) || typeof p.stoppedAt !== "string"
      || !(Date.parse(p.stoppedAt) >= Date.parse(input.createdAt))) return none;
    if ((await bindings.list()).some(other => other.sessionId !== sessionId
        && (other.nativeSessionId === b.nativeSessionId || other.transcriptPath === b.transcriptPath))) return none;
    const observedAt = new Date().toISOString();
    const bytes = await prefix(fs, b.transcriptPath, p.length);
    if (hash(bytes) !== p.sha256) return none;
    const current = await bindings.read(sessionId);
    if (!current || current.sessionId !== sessionId || current.nativeSessionId !== b.nativeSessionId
      || current.cwd !== b.cwd || current.transcriptPath !== b.transcriptPath) return none;
    const turn = inspect(bytes);
    if (!turn || turn.turn !== turnNumber || turn.step !== p.step || turn.offset !== p.offset) return none;
    if (input.initialText !== undefined && !sameQuestion(turn.question, input.initialText)) return none;
    const id = `${b.nativeSessionId}:${turn.step}`;
    const nativeSessionId = b.nativeSessionId;
    const result = completedResult(none, { id, kind: "Stop", nativeSessionId, occurredAt: p.stoppedAt, text: turn.text }, input);
    // A prior result is still valid after another turn begins, but can no longer prove readiness.
    return (await fs.lstat(b.transcriptPath)).size === bytes.length
      ? { ...result, nativeReadiness: { nativeSessionId, observedAt } } : result;
  } catch { return none; }
}
