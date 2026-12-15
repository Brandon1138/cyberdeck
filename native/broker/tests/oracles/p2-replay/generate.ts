// node --import tsx native/broker/tests/oracles/p2-replay/generate.ts
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FleetProjection } from "../../../../../src/broker/fleet-projection.js";
import type { BrokerServerOptions } from "../../../../../src/broker/server/options.js";
import { activityCoordinationStore } from "../../../../../src/orchestration/activity-coordination-store.js";
import { AgentActivityStore } from "../../../../../src/persistence/agent-activity-store.js";
import { WorkerCoordinationStore } from "../../../../../src/persistence/worker-coordination-store.js";

async function fleet() {
  let now = 0;
  const sessions = [0, 1, 2, 3].map(n => ({
    id: `00000000-0000-4000-8000-00000000000${n}`, kind: "worker", exitCode: 0,
  }));
  const options = {
    registry: { list: () => sessions, workerTruth: () => ({}) },
    fleetProjects: { list: async () => [] },
  } as unknown as BrokerServerOptions;
  const projection = new FleetProjection(options, () => now);
  const first = await projection.read();
  now += 2001;
  sessions.pop();
  const removed = await projection.read(first.retained.version, first.retained);
  now += 2001;
  sessions.reverse();
  const reordered = await projection.read(removed.retained.version, removed.retained);
  return JSON.parse(JSON.stringify([removed.reply, reordered.reply]).replaceAll(projection.epoch, "<epoch>"));
}

async function activity() {
  const root = await mkdtemp(join(tmpdir(), "cd-replay-"));
  try {
    const activity = await AgentActivityStore.open(join(root, "activity"));
    try {
      const fixture = new URL("../../fixtures/store/ts/orchestration/worker-coordination-v1.jsonl", import.meta.url);
      const row = JSON.parse((await readFile(fixture, "utf8")).split("\n")[1]!);
      const log = activityCoordinationStore(new WorkerCoordinationStore(root), activity);
      const run = row.events[0].workerId;
      await log.append({ subjects: row.subjects, events: [row.events[0]] });
      const before = await activity.read(run);
      await log.append({ audits: row.audits });
      const next = await activity.readSession(run, before[0]!.sequence);
      if (before.length !== 1 || next.length !== 1) throw new Error("expected report then audit");
      for (const event of [...before, ...next]) event.observedAt = "<time>";
      return { before, next, health: activity.health() };
    } finally { await activity.close(); }
  } finally { await rm(root, { recursive: true, force: true }); }
}

await writeFile(new URL("expected.json", import.meta.url),
  JSON.stringify({ fleet: await fleet(), activity: await activity() }) + "\n");
