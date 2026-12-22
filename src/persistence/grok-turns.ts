import { randomUUID } from "node:crypto";
import * as fs from "node:fs/promises";
import { join } from "node:path";
import { completedResult, hash, pendingResult, prefix, uuid, type ProviderResultTarget } from "../orchestration/provider-transcript.js";
import type { WorkerTurnObservation } from "../orchestration/session/worker-turn-ports.js";
import type { GrokConfig } from "../providers/grok/binding.js";

const missing = (e: unknown) => (e as NodeJS.ErrnoException)?.code === "ENOENT";
const validId = /^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,255}$/u;
const MAX_RECORD = 2 * 1024 * 1024;
const readBinding = (path: string) => prefix(fs, path, undefined, 16_384);

/** Store just the final ACP answer, before any UI escaping, never the prompt or tool stream. */
export async function grokTurnWriter(config: GrokConfig, nativeSessionId: string, resume: boolean) {
  if (config.kind !== "worker" || !uuid.test(config.id)) return;
  const dir = config.binding + ".turns";
  const bytes = await readBinding(config.binding);
  const binding = JSON.parse(bytes.toString("utf8"));
  if (binding.id !== config.id || binding.cwd !== config.cwd || binding.kind !== config.kind ||
      binding.nativeSessionId !== nativeSessionId || !validId.test(nativeSessionId)) {
    throw new Error("Grok Build response binding mismatch");
  }
  if (!resume) await fs.mkdir(dir, { mode: 0o700 });
  const stat = await fs.lstat(dir);
  if (!stat.isDirectory() || (stat.mode & 0o077) || stat.uid !== process.getuid?.() ||
      await fs.realpath(dir) !== dir) throw new Error("Invalid Grok Build response directory");
  const existing = (await fs.readdir(dir)).filter(name => name.endsWith(".json"));
  const ordinals = new Set(existing);
  for (let i = 1; i <= existing.length; i++) {
    if (!ordinals.has(i + ".json")) throw new Error("Grok Build response history is incomplete");
  }
  let ordinal = existing.length;
  const identity = hash(bytes);
  return async (text: string) => {
    if (hash(await readBinding(config.binding)) !== identity || await fs.realpath(dir) !== dir) {
      throw new Error("Grok Build response binding changed");
    }
    const turn = ordinal + 1;
    const body = JSON.stringify({ sessionId: config.id, nativeSessionId, turn, bindingHash: identity,
      completedAt: new Date().toISOString(), stopReason: "end_turn", text, sha256: hash(Buffer.from(text)) }) + "\n";
    if (Buffer.byteLength(body) > MAX_RECORD) throw new Error("Grok Build response too large");
    const tmp = join(dir, "." + randomUUID());
    const file = await fs.open(tmp, "wx", 0o600);
    try {
      await file.writeFile(body);
      await file.sync();
      await fs.link(tmp, join(dir, turn + ".json"));
      ordinal = turn;
    } finally { await file.close(); await fs.unlink(tmp); }
  };
}

export async function observeGrokTurn(root: string, input: ProviderResultTarget,
  completed: number): Promise<WorkerTurnObservation | undefined> {
  const { sessionId, turnNumber } = input;
  if (!uuid.test(sessionId)) return;
  const path = join(root, "grok", "bindings", sessionId + ".json");
  const dir = path + ".turns";
  const none = pendingResult("grok", input);
  try {
    try { await fs.lstat(dir); } catch (e) { return missing(e) ? undefined : none; }
    if (turnNumber !== completed + 1) return none;
    const data = await prefix(fs, join(dir, turnNumber + ".json"), undefined, MAX_RECORD);
    const p = JSON.parse(data.toString("utf8"));
    const bytes = await readBinding(path);
    const b = JSON.parse(bytes.toString("utf8"));
    if (b.id !== sessionId || b.kind !== "worker" || b.cwd !== input.cwd || p.sessionId !== sessionId
      || typeof b.nativeSessionId !== "string" || !validId.test(b.nativeSessionId) || b.nativeSessionId !== p.nativeSessionId
      || p.bindingHash !== hash(bytes) || p.turn !== turnNumber || p.stopReason !== "end_turn"
      || typeof p.text !== "string" || hash(Buffer.from(p.text)) !== p.sha256 || typeof p.completedAt !== "string"
      || !(Date.parse(p.completedAt) >= Date.parse(input.createdAt))) return none;
    return completedResult(none, { id: `${b.nativeSessionId}:${turnNumber}`, kind: "end_turn",
      nativeSessionId: b.nativeSessionId, occurredAt: p.completedAt, text: p.text });
  } catch { return none; }
}
