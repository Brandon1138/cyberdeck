import { createHash } from "node:crypto";
import type { WorkerTurnObservation } from "./session/worker-turn-ports.js";

export const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/iu;
const MAX_TRANSCRIPT = 64 * 1024 * 1024;
export const hash = (bytes: Buffer) => createHash("sha256").update(bytes).digest("hex");

export async function prefix(fs: Pick<typeof import("node:fs/promises"), "realpath" | "open" | "lstat" | "constants">,
  path: string, length?: number, max = MAX_TRANSCRIPT): Promise<Buffer> {
  if (await fs.realpath(path) !== path) throw new Error("Indirect provider source");
  const { O_RDONLY, O_NOFOLLOW, O_NONBLOCK } = fs.constants;
  const f = await fs.open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
  try {
    const before = await f.stat();
    const size = length ?? before.size;
    if (!before.isFile() || !Number.isSafeInteger(size) || size <= 0 || size > max
        || size > before.size || before.uid !== process.getuid?.()) throw new Error("Unsafe provider source");
    const bytes = Buffer.alloc(size);
    for (let offset = 0; offset < size;) {
      const part = await f.read(bytes, offset, size - offset, offset);
      if (!part.bytesRead) throw new Error("Truncated provider source");
      offset += part.bytesRead;
    }
    const after = await fs.lstat(path);
    if (after.dev !== before.dev || after.ino !== before.ino || after.size !== before.size
        || after.ctimeMs !== before.ctimeMs) throw new Error("Unstable provider source");
    return bytes;
  } finally { await f.close(); }
}

export interface ProviderResultTarget {
  sessionId: string;
  turnNumber: number;
  cwd: string;
  createdAt: string;
  orchestratorGeneration?: number;
  initialInstructionId?: string | undefined;
  initialText?: string;
}

/**
 * Private Stop/ACP proof shared with native sessions/core/observation/managed.rs.
 * The launch config or hook fixes generation and instruction ID. The hash covers
 * the actual user request before Grok adds role instructions, or Antigravity's
 * trimmed lastUserInput checked against its wrapped USER_INPUT transcript.
 */
export function orchestratorProof(provider: "antigravity" | "grok", generation: number, turn: number,
  instructionId?: string, message?: string) {
  if (!Number.isSafeInteger(generation) || generation < 1) throw new Error("Invalid result generation");
  if (turn !== 1 || instructionId === undefined) return { provider, generation };
  if (generation !== 1 || !uuid.test(instructionId) || !message?.trim()) throw new Error("Invalid launch result");
  return { provider, generation, instructionId,
    requestSha256: hash(Buffer.from(provider === "antigravity" ? message.trim() : message)) };
}

export function matchesResult(provider: "antigravity" | "grok", target: ProviderResultTarget,
  proof: Record<string, unknown>): boolean {
  const generation = target.orchestratorGeneration;
  if (generation === undefined) return proof["generation"] === undefined && proof["provider"] === undefined;
  const expected = orchestratorProof(provider, generation, target.turnNumber, target.initialInstructionId, target.initialText);
  return expected.provider === proof["provider"] && expected.generation === proof["generation"]
    && expected.instructionId === proof["instructionId"] && expected.requestSha256 === proof["requestSha256"];
}

export function pendingResult(provider: "antigravity" | "grok", { sessionId, turnNumber }: ProviderResultTarget): WorkerTurnObservation {
  return { sessionId, turnNumber, provider, turns: [], nativeFallbackAllowed: false, nativeActivity: "unknown" };
}

export function completedResult(base: WorkerTurnObservation, result: {
  id: string; kind: "Stop" | "end_turn"; nativeSessionId: string; occurredAt: string; text: string;
}, target: ProviderResultTarget): WorkerTurnObservation {
  const { id, kind, nativeSessionId, occurredAt, text } = result;
  const identity = target.orchestratorGeneration === undefined ? {} : {
    generation: target.orchestratorGeneration,
    ...(target.turnNumber === 1 && target.initialInstructionId ? { instructionId: target.initialInstructionId } : {}),
  };
  return { ...base, nativeSessionId, nativeSourceAvailable: true, nativeSourceStatus: "available",
    nativeActivity: "idle", nativeActivityEvidence: { id, kind, nativeSessionId, providerTurnId: id, occurredAt },
    turns: [{ providerTurnId: id, providerOccurredAt: occurredAt, text,
      transport: "provider-native", data: { nativeSessionId, nativeActivityId: id, nativeTimestampKnown: true, ...identity } }] };
}
