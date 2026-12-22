import { randomUUID } from "node:crypto";
import * as fs from "node:fs/promises";
import { join } from "node:path";
import { completedResult, hash, matchesResult, orchestratorProof, pendingResult, prefix, uuid, type ProviderResultTarget } from "../orchestration/provider-transcript.js";
import type { WorkerTurnObservation } from "../orchestration/session/worker-turn-ports.js";
import type { GrokConfig } from "../providers/grok/binding.js";

const missing = (e: unknown) => (e as NodeJS.ErrnoException)?.code === "ENOENT";
const validId = /^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,255}$/u;
const MAX_RECORD = 2 * 1024 * 1024;
const readBinding = (path: string) => prefix(fs, path, undefined, 16_384);

/** Store just the final ACP answer, before any UI escaping, never the prompt or tool stream. */
export async function grokTurnWriter(config: GrokConfig, nativeSessionId: string, resume: boolean) {
  const orchestrator = config.kind === "orchestrator" && config.generation !== undefined;
  if ((!orchestrator && config.kind !== "worker") || !uuid.test(config.id)) return;
  const dir = config.binding + ".turns";
  const bytes = await readBinding(config.binding);
  const binding = JSON.parse(bytes.toString("utf8"));
  if (binding.id !== config.id || binding.cwd !== config.cwd || binding.kind !== config.kind ||
      binding.nativeSessionId !== nativeSessionId || !validId.test(nativeSessionId)) {
    throw new Error("Grok Build response binding mismatch");
  }
  if (!resume) await fs.mkdir(dir, { mode: 0o700 });
  // A pre-upgrade orchestrator has no answer index. Never restart its ordinal at one.
  const stat = await fs.lstat(dir).catch(e => {
    if (resume && orchestrator && missing(e)) return undefined;
    throw e;
  });
  if (!stat) return;
  if (!stat.isDirectory() || (stat.mode & 0o077) || stat.uid !== process.getuid?.() ||
      await fs.realpath(dir) !== dir) throw new Error("Invalid Grok Build response directory");
  const existing = (await fs.readdir(dir)).filter(name => name.endsWith(".json"));
  const ordinals = new Set(existing);
  for (let i = 1; i <= existing.length; i++) {
    if (!ordinals.has(i + ".json")) throw new Error("Grok Build response history is incomplete");
  }
  let ordinal = existing.length;
  const identity = hash(bytes);
  return async (text: string, message?: string) => {
    if (hash(await readBinding(config.binding)) !== identity || await fs.realpath(dir) !== dir) {
      throw new Error("Grok Build response binding changed");
    }
    const turn = ordinal + 1;
    const proof = orchestrator ? orchestratorProof("grok", config.generation!, turn, config.initialInstructionId, message) : {};
    const body = JSON.stringify({ sessionId: config.id, nativeSessionId, turn, bindingHash: identity, ...proof,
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
  const orchestrator = input.orchestratorGeneration !== undefined;
  const none = pendingResult("grok", input);
  if (!orchestrator && input.initialInstructionId !== undefined) return none;
  if (!uuid.test(sessionId)) return orchestrator ? none : undefined;
  const path = join(root, "grok", "bindings", sessionId + ".json");
  const dir = path + ".turns";
  try {
    try { await fs.lstat(dir); } catch (e) { return missing(e) && !orchestrator ? undefined : none; }
    if (turnNumber !== completed + 1) return none;
    const data = await prefix(fs, join(dir, turnNumber + ".json"), undefined, MAX_RECORD);
    const p = JSON.parse(data.toString("utf8"));
    const bytes = await readBinding(path);
    const b = JSON.parse(bytes.toString("utf8"));
    if (b.id !== sessionId || b.kind !== (orchestrator ? "orchestrator" : "worker") || b.cwd !== input.cwd || p.sessionId !== sessionId
      || !matchesResult("grok", input, p) || (orchestrator && !p.text?.trim())
      || typeof b.nativeSessionId !== "string" || !validId.test(b.nativeSessionId) || b.nativeSessionId !== p.nativeSessionId
      || p.bindingHash !== hash(bytes) || p.turn !== turnNumber || p.stopReason !== "end_turn"
      || typeof p.text !== "string" || hash(Buffer.from(p.text)) !== p.sha256 || typeof p.completedAt !== "string"
      || !(Date.parse(p.completedAt) >= Date.parse(input.createdAt))) return none;
    return completedResult(none, { id: `${b.nativeSessionId}:${turnNumber}`, kind: "end_turn",
      nativeSessionId: b.nativeSessionId, occurredAt: p.completedAt, text: p.text }, input);
  } catch { return none; }
}
