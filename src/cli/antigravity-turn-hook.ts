import { randomUUID } from "node:crypto";
import * as fs from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { AntigravityConversationBindingSchema } from "../domain/antigravity-conversation-binding.js";
import { hash, prefix, uuid } from "../orchestration/provider-transcript.js";
import { directory, inspect, sameQuestion, transcriptPaths } from "../orchestration/antigravity-transcript.js";

/** A terminal repaint cannot certify an answer. Persist only its source coordinates and digest. */
export async function recordAntigravityTurn(opts: {
  stateDirectory: string; sessionId: string; event: string; payload: string; now?: () => string;
}, home = homedir()): Promise<void> {
  const { stateDirectory: root, sessionId, event } = opts;
  if (!uuid.test(sessionId) || !["PreInvocation", "Stop"].includes(event)) return;
  const e = JSON.parse(opts.payload);
  if (e.hookEventName !== event || typeof e.conversationId !== "string" || !uuid.test(e.conversationId)
    || (e.rootConversationId && e.rootConversationId !== e.conversationId)) return;
  const path = e.transcriptPath;
  if (!transcriptPaths(e.conversationId).some(name => path === join(home, name))) return;
  const source = join(root, "threads", "antigravity-conversations", `${sessionId}.json`);
  const binding = AntigravityConversationBindingSchema.parse(
    JSON.parse((await prefix(fs, source, undefined, 16_384)).toString("utf8")),
  );
  if (binding.sessionId !== sessionId || binding.nativeSessionId !== e.conversationId || binding.cwd !== e.cwd
    || binding.transcriptPath !== path) return;
  const dir = directory(root, sessionId);
  await fs.mkdir(dir, { recursive: true, mode: 0o700 });
  if (await fs.realpath(dir) !== dir || event !== "Stop" || e.fullyIdle !== true
    || e.terminationReason !== "NO_TOOL_CALL" || e.error || e.continuationActive
    || typeof e.lastUserInput !== "string") return;
  const bytes = await prefix(fs, path);
  const completed = inspect(bytes);
  if (!completed || !sameQuestion(completed.question, e.lastUserInput)) return;
  const proof = { sessionId, nativeSessionId: binding.nativeSessionId, cwd: binding.cwd,
    transcriptPath: path, turn: completed.turn, step: completed.step, offset: completed.offset,
    length: bytes.length, sha256: hash(bytes), stoppedAt: opts.now?.() ?? new Date().toISOString() };
  const pathOut = join(dir, `${proof.turn}.json`);
  const tmp = join(dir, `.${randomUUID()}.tmp`);
  await fs.writeFile(tmp, JSON.stringify(proof) + "\n", { mode: 0o600, flag: "wx" });
  try {
    await fs.link(tmp, pathOut);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
  } finally { await fs.unlink(tmp); }
}
