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
}

export function pendingResult(provider: "antigravity" | "grok", { sessionId, turnNumber }: ProviderResultTarget): WorkerTurnObservation {
  return { sessionId, turnNumber, provider, turns: [], nativeFallbackAllowed: false, nativeActivity: "unknown" };
}

export function completedResult(base: WorkerTurnObservation, result: {
  id: string; kind: "Stop" | "end_turn"; nativeSessionId: string; occurredAt: string; text: string;
}): WorkerTurnObservation {
  const { id, kind, nativeSessionId, occurredAt, text } = result;
  return { ...base, nativeSessionId, nativeSourceAvailable: true, nativeSourceStatus: "available",
    nativeActivity: "idle", nativeActivityEvidence: { id, kind, nativeSessionId, providerTurnId: id, occurredAt },
    turns: [{ providerTurnId: id, providerOccurredAt: occurredAt, text,
      transport: "provider-native", data: { nativeSessionId, nativeActivityId: id, nativeTimestampKnown: true } }] };
}
