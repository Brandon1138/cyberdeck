// Run after generate.ts. Only use fresh private directories.
import { strict as assert } from "node:assert";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { z } from "zod";
import { agentMethods } from "../../../../../src/broker/server/agent-methods.js";
import { fleetMethods } from "../../../../../src/broker/server/fleet-methods.js";
import { OrchestratorNotificationDelivery } from "../../../../../src/broker/orchestrator-notification-delivery.js";
import { OrchestratorAttentionSchema } from "../../../../../src/domain/orchestrator-attention.js";
import { compactTerminalResult } from "../../../../../src/domain/terminal-replay.js";
import { InstructionQueue } from "../../../../../src/orchestration/instruction-queue.js";
import { successionWait } from "../../../../../src/orchestration/orchestrator-attention-succession.js";
import { OrchestratorControllerDirectory } from "../../../../../src/orchestration/orchestrator-controller-directory.js";
import { OrchestratorNotificationControlPlane } from "../../../../../src/orchestration/orchestrator-notification-control.js";
import { InstructionStore } from "../../../../../src/persistence/instruction-store.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { OrchestratorAttentionStore } from "../../../../../src/persistence/orchestrator-attention-store.js";
import { OrchestratorNoticeFiles } from "../../../../../src/persistence/orchestrator-notice-files.js";
import { OrchestratorNotificationStore } from "../../../../../src/persistence/orchestrator-notification-store.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { WorkerLedgerStore } from "../../../../../src/persistence/worker-ledger-store.js";

const source = JSON.parse(await readFile(new URL("expected.json", import.meta.url), "utf8"));
const { stamp, seed, steps } = source;
const cid = "orchestrator:fleet";
const log = "orchestration/orchestrator-notifications-v1.jsonl";
const actorSessionId = steps[0].params.actorSessionId;
const arm = JSON.parse(steps[5].changes[Object.keys(steps[5].changes).find(k => k.endsWith(".json"))!].body);
const root = await mkdtemp(join(tmpdir(), "notify-fixes-"));
const file = async (name: string, value: string | Buffer) => {
  await mkdir(dirname(join(root, name)), { recursive: true, mode: 0o700 });
  await writeFile(join(root, name), value, { mode: 0o600 });
};
const ids: string[] = [];
const inbox = new OrchestratorNotificationStore(root, {
  now: () => stamp,
  idFactory: () => {
    const id = "00000000-0000-4000-8000-" + (700 + ids.length).toString().padStart(12, "0");
    ids.push(id);
    return id;
  },
});
const bindings = new OrchestratorStore(root);
const instructions = new InstructionQueue({} as never, bindings, new InstructionStore(root));
const delivery = new OrchestratorNotificationDelivery({ controllers: new OrchestratorControllerDirectory(bindings),
  registry: {} as never, instructions, inbox, noticeFiles: new OrchestratorNoticeFiles(root), now: () => Date.parse(stamp) });
const notifications = new OrchestratorNotificationControlPlane({ bindings, inbox, registry: {} as never, delivery });
async function failure(method: string, params: Record<string, unknown>) {
  try {
    const handler = agentMethods[method] ?? fleetMethods[method]!;
    await handler({ options: { notifications, instructions } } as never, {} as never,
      { type: "request", id: 1, method, params });
  } catch (e) {
    if (!(e instanceof Error)) throw e;
    return { method, params, code: e instanceof z.ZodError ? "INVALID_REQUEST" : "code" in e ? e.code : "INTERNAL_ERROR",
      message: e.message.replaceAll(root, "<state>").replace(/\.notice\.json\.[a-f0-9-]{36}\.tmp/u, ".notice.json.<uuid>.tmp") };
  }
  throw new Error("Expected dispatch to fail for " + method);
}
try {
  for (const [path, entry] of Object.entries(seed) as [string, {body?: string}][]) {
    if (entry.body !== undefined) await file(path, entry.body);
  }
  const malformed = Buffer.from(seed[log].body);
  malformed[malformed.indexOf("first")] = 0xff;
  await file(log, malformed);
  await inbox.load();
  const configure = { actorSessionId, policy: { quietMinutes: 3 } };
  await notifications.configure(configure);
  await inbox.load();
  const repaired = { configure, ids: ids.splice(0), bytes: (await readFile(inbox.path)).toString("base64"),
    summary: inbox.listPending(cid, 0, 1)[0]!.summary };
  await file(log, seed[log].body);
  await inbox.load();
  await mkdir(join(root, "orchestrators", actorSessionId, "notice.json"), { recursive: true });
  const notice = { ...await failure("agent.notifications.notice", { actorSessionId }),
    ids: ids.splice(0), bytes: await readFile(inbox.path, "utf8") };
  assert.equal(notice.code, "EISDIR");
  const errors = [];
  for (const body of ["{}\n", "{\n"]) {
    await file("orchestration/instructions.jsonl", body);
    for (const step of [steps[20], steps[24]]) {
      errors.push({ body, ...await failure(step.method, step.params) });
    }
  }
  const attention = new OrchestratorAttentionStore(root);
  const max = "ffffffff-ffff-ffff-ffff-ffffffffffff";
  const valid = await attention.update(cid, async () => ({ ...arm, epoch: max }));
  assert.equal((await attention.get(cid))?.epoch, max);
  assert.equal((await attention.list())[0]?.epoch, max);
  const lower = await readFile(attention.path(cid), "utf8");
  const invalid = { ...valid!, epoch: max.toUpperCase() };
  await assert.rejects(attention.update(cid, async () => invalid), z.ZodError);
  await writeFile(attention.path(cid), JSON.stringify(invalid) + "\n");
  await assert.rejects(attention.get(cid), { code: "ATTENTION_CORRUPT" });
  await assert.rejects(attention.list(), { code: "ATTENTION_CORRUPT" });
  await rm(attention.path(cid));

  const resident = bindings.strigoi;
  const initial = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8"));
  const state = JSON.parse(initial.before["orchestration/strigoi/records.jsonl"].body).state;
  const previous = state.activeBinding.sessionId;
  await resident.compareAndSwap(0, "initial", { ...state, transition: { id: "episode", phase: "sealed",
    reason: "renew", attempts: 0, expectedIncarnation: 1, predecessor: { sessionId: previous, incarnation: 1, generation: 3 } } });
  const ledger = JSON.parse(await readFile(new URL("../../fixtures/store/rust/threads/turn-ledgers/" + previous + ".json", import.meta.url), "utf8"));
  ledger.turns[0].data.outcome = "cancelled";
  ledger.lastNativeTurn.data.outcome = "cancelled";
  await new WorkerLedgerStore(root).write(previous, ledger);
  const transcripts = new ThreadTranscriptStore(root);
  const epoch = arm.epoch;
  await attention.update(cid, async () => OrchestratorAttentionSchema.parse({ ...arm,
    actorSessionId: previous, bindingKey: "resident:strigoi",
    pendingIntent: { epoch, messageId: epoch, createdAt: stamp, coverage: [] },
    lastWake: { epoch, messageId: actorSessionId, intendedAt: stamp, holdReason: "prior evidence" },
  }));
  const before = await readFile(attention.path(cid), "utf8");
  const at = "2026-12-15T00:02:00.000Z";
  const next = await attention.update(cid, async current =>
    successionWait({ resident, transcripts, now: () => at } as never, current!));
  assert.equal(next?.status, "cancelled");
  assert.equal(next?.lastWake?.holdReason, "prior evidence");
  const succession = { at, before, after: await readFile(attention.path(cid), "utf8"),
    state: await readFile(resident.path, "utf8"), ledger };
  const previews = [
    "Tests passed\n› Explain this codebase", "› real prompt\nAnswer\n› Describe a task for a new session",
    "old\n> user prompt\nAnswer\nAsk about this codebase", "prior\n› real question",
    "old\x1b[2J\x1b[31mTests\x1b[2Cpassed\x1b[0m\r\nComposing 12 tokens\n> Plan mode: investigate",
    "A\nA\nWorking...\nA\n15% context left\nComposer 2\nGemini test · high",
    "Worked for days\nReasoned for 3s\nhttps://chatgpt.com/codex?app-landing-page=true",
  ].map(input => ({ input, result: compactTerminalResult(input) }));
  await writeFile(new URL("fixes.json", import.meta.url),
    JSON.stringify({ repaired, notice, errors, lower, succession, previews }, null, 2) + "\n");
} finally {
  await rm(root, { recursive: true, force: true });
}
