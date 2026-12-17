// Run from the repository root with node --import tsx. No broker or transports.
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { AgentActivityStore } from "../../../../../src/persistence/agent-activity-store.js";
import { activityMethods } from "../../../../../src/broker/server/activity-methods.js";
import { id } from "../../../../../scripts/bench-state-fixtures.js";

const dir = await mkdtemp(join(tmpdir(), "cd-reads-"));
const runId = id(4), sessionId = id(5);
const event = (n: number) => ({
  schemaVersion: 1, eventId: id(n), sourceKey: "coordination:test:" + n,
  runId, workerId: runId, sessionId,
  observedAt: n < 3 ? "2000-01-01T00:00:00.000Z" : "2099-01-01T00:00:00.000Z",
  kind: "worker.lifecycle", provenance: "broker", coverage: "complete-for-source",
  operation: "lifecycle", outcome: "observed",
} as const);
const steps = [
  ["health"], ["pin", true], ["append", event(1)], ["append", event(2)],
  ["append", event(2)], ["pin", false], ["append", event(3)], ["reopen"],
] as const;
const snapshots = [];
let activity = await AgentActivityStore.open(dir);
try {
  for (const [action, input] of steps) {
    if (action === "pin") await activity.pin(runId, input);
    if (action === "append") await activity.capture(input, true);
    if (action === "reopen") {
      await activity.close();
      activity = await AgentActivityStore.open(dir);
    }
    const server = { options: { activity } } as never;
    const call = (method: string, params: unknown) =>
      activityMethods[method]!(server, {} as never, { params } as never);
    snapshots.push([await call("activity.health", {}), await call("activity.read", { runId })]);
  }
  await writeFile(new URL("activity.json", import.meta.url),
    JSON.stringify({ runId, steps, snapshots }) + "\n");
} finally {
  await activity.close();
  await rm(dir, { recursive: true, force: true });
}
