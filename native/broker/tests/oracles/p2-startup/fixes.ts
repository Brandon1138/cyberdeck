// Inputs and expected results are produced together by the real TS boundary.
import { mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { z } from "zod";
import { at, id } from "../../../../../scripts/bench-state-fixtures.js";
import { FleetProjectService } from "../../../../../src/broker/fleet-project-service.js";
import { ClientFrameSchema } from "../../../../../src/broker/protocol/frames.js";
import { JsonlDecoder } from "../../../../../src/broker/protocol/jsonl.js";
import { activityMethods } from "../../../../../src/broker/server/activity-methods.js";
import { AgentActivityStore } from "../../../../../src/persistence/agent-activity-store.js";
import { FleetPreferenceStore } from "../../../../../src/persistence/fleet-preference-store.js";
import { WorkerExecutionStore } from "../../../../../src/persistence/worker-execution-store.js";

async function fresh<T>(work: (root: string) => Promise<T>) {
  const root = await mkdtemp("/tmp/cd-startup-fix-");
  try { return await work(root); }
  finally { await rm(root, { recursive: true, force: true }); }
}

export function projects(root: string) {
  return new FleetProjectService({
    store: new FleetPreferenceStore(root),
    gitIn: () => { throw new Error("unexpected git discovery"); },
  });
}

async function fleet(root: string) {
  const path = join(root, "ui/fleet-preferences.jsonl");
  const results = [];
  for (let i = 0; i < 2; i++) {
    await projects(root).seed([]);
    const bytes = await readFile(path, "utf8");
    const { eventId, persistedAt } = JSON.parse(bytes);
    results.push(bytes.replace(eventId, "<uuid>").replace(persistedAt, "<time>"));
  }
  return { results, mode: (await stat(path)).mode & 0o777 };
}

async function recovery(root: string, value: string) {
  const execution = {
    schemaVersion: 1, ref: { brokerId: id(1), executionId: value, workerId: id(3), sessionId: id(4),
      generation: 1, executor: "host", workspaceId: "w" },
    request: { executor: "host", profile: "host-compatible" }, phase: "running", updatedAt: at,
  };
  const exec = JSON.stringify(execution) + "\n";
  await writeFile(join(root, "execution-broker-id"), id(1));
  await writeFile(join(root, "worker-executions.jsonl"), exec);
  const execOk = await WorkerExecutionStore.open(root).then(() => true, () => false);
  const dir = join(root, "activity");
  await mkdir(dir);
  const path = join(dir, "activity.jsonl");
  const row = {
    schemaVersion: 1, eventId: id(2), sequence: 1, sourceKey: "test",
    runId: id(3), workerId: id(3), sessionId: id(4), observedAt: at,
    kind: "worker.control", provenance: "broker", coverage: "complete-for-source", operation: "control",
    coordination: { auditId: value, reportId: "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF" },
  };
  const input = JSON.stringify(row) + "\npartial";
  await writeFile(path, input);
  const activityOk = await AgentActivityStore.open(dir).then(async s => { await s.close(); return true; }, () => false);
  const evidence = (await readdir(dir)).filter(f => f.startsWith("activity-torn-tail-"));
  return { value, exec, execOk, input, activityOk, output: await readFile(path, "utf8"), evidence };
}

async function pins(root: string) {
  const activity = await AgentActivityStore.open(root);
  const server = { options: { activity } } as never;
  const call = (method: string, params: unknown) =>
    activityMethods[method]!(server, {} as never, { params } as never);
  const runId = id(1);
  const overflow = [];
  for (const raw of [
    '{"runId":"' + runId + '","pinned":1e400}',
    '{"runId":-1e400,"pinned":1e400,"xyz":[1e400],"3":null}',
    '1e400',
    '{"runId":1e400,"runId":"' + runId + '","pinned":-1e400}',
  ]) {
    const line = '{"type":"request","id":1,"method":"activity.pin","params":' + raw + '}\n';
    const [frame] = new JsonlDecoder(ClientFrameSchema).push(Buffer.from(line));
    if (frame?.type !== "request") throw new Error("invalid oracle envelope");
    try { await call(frame.method, frame.params); throw new Error("expected invalid pin"); }
    catch (error) {
      if (!(error instanceof z.ZodError)) throw error;
      overflow.push({ line, code: "INVALID_REQUEST", message: error.message });
    }
  }
  const path = join(root, "activity-pins.json");
  await mkdir(path);
  const failure = await call("activity.pin", { runId, pinned: true }).then(
    () => { throw new Error("expected rename failure"); },
    (e: NodeJS.ErrnoException) => ({
      code: e.code, message: e.message.replaceAll(root, "<root>").replace(/\.[a-f0-9-]{36}\.pending/, ".<uuid>.pending"),
    }),
  );
  await rm(path, { recursive: true });
  const snapshots = [];
  for (const pinned of [undefined, true, false]) {
    if (pinned !== undefined) await call("activity.pin", { runId, pinned });
    const read = await call("activity.read", { runId }) as { health: { pinned: number } };
    const session = await call("activity.readSession", { sessionId: runId }) as { health: { pinned: number } };
    snapshots.push([activity.health().pinned, read.health.pinned, session.health.pinned]);
  }
  const order: number[] = [];
  await Promise.all(Array.from({ length: 16 }, async (_, i) => {
    await call("activity.pin", { runId, pinned: i % 2 === 0 });
    order.push(i + 1);
  }));
  const bytes = await readFile(path, "utf8");
  await activity.close();
  return { runId, overflow, failure, snapshots, order, bytes };
}

export async function fixes() {
  const max = "ffffffff-ffff-ffff-ffff-ffffffffffff";
  const uuids = [];
  for (const value of [max.toUpperCase(), "F" + max.slice(1), max]) {
    uuids.push(await fresh(root => recovery(root, value)));
  }
  return { fleet: await fresh(fleet), uuids, pins: await fresh(pins) };
}
