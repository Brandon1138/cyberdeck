// Run from the repository root with Node 24 and --import tsx.
// Only the final composer operation is simulated. The queue, resident gate,
// routing, canonical binding authority and instruction store are production TS.
import { mkdtemp, mkdir, writeFile, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { InstructionQueue } from "../../../../../src/orchestration/instruction-queue.js";
import { StrigoiDelivery } from "../../../../../src/orchestration/strigoi-delivery.js";
import { StrigoiAdmission } from "../../../../../src/orchestration/strigoi-admission.js";
import { InstructionRefusedError } from "../../../../../src/orchestration/session/session-registry-ports.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { InstructionStore } from "../../../../../src/persistence/instruction-store.js";
import type { InstructionAdmission } from "../../../../../src/domain/instruction.js";

const { before } = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8"));
const session = JSON.parse(before["sessions/catalog.jsonl"].body).record;
const output = [];
const at = "2026-12-15T00:00:00.123Z";
for (const mode of ["ambiguous", "refused", "queued", "frozen", "rendered"]) {
  const root = await mkdtemp(join(tmpdir(), "p2-close-"));
  try {
    const path = "orchestration/strigoi/records.jsonl";
    await mkdir(dirname(join(root, path)), { recursive: true, mode: 0o700 });
    await writeFile(join(root, path), before[path].body, { mode: 0o600 });
    const bindings = new OrchestratorStore(root);
    const store = new InstructionStore(root);
    let writes = 0;
    const registry = {
      get: () => session,
      submitInstruction: (...args: unknown[]) => (args.at(-1) as InstructionAdmission)(async () => {
        writes++;
        if (mode === "ambiguous") throw Error("uncertain");
        if (mode === "refused") throw new InstructionRefusedError();
        if (mode === "queued") return { state: "queued", hold: "observation-changed", at };
        return { state: "rendered", at, expectedTurn: 1 };
      }),
    };
    const admission = new StrigoiAdmission(bindings.strigoi, bindings, registry as never);
    const queue = new InstructionQueue(registry as never, bindings, store, undefined, admission);
    new StrigoiDelivery({ repository: bindings.strigoi, bindings, instructions: queue, registry: registry as never,
      admission, authorizeWorker: async () => { throw Error("unexpected worker"); },
      workflows: { continuationHolds: async () => [] }, demand: async () => false });
    await store.put({ id: "20000000-0000-4000-8000-000000000001", message: mode,
      messageId: "20000000-0000-4000-8000-000000000002", actorSessionId: session.id,
      targetSessionId: session.id, createdAt: at, updatedAt: at, hop: 0, status: "accepted",
      logicalRecipient: { kind: "resident", key: "resident:strigoi" } });
    if (mode === "frozen") await admission.freeze({ sessionId: session.id, generation: session.generation, incarnation: 1 });
    let error;
    try { await queue.flush("resident:strigoi"); }
    catch (e) { if (mode !== "ambiguous") throw e; error = (e as Error).message; }
    await queue.flush(session.id);
    const log = (await readFile(store.path, "utf8")).replaceAll(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/g, at);
    output.push({ mode, writes, error, log });
  } finally { await rm(root, { recursive: true, force: true }); }
}
await writeFile(new URL("routing.json", import.meta.url), JSON.stringify({ at, cases: output }, null, 2) + "\n");
