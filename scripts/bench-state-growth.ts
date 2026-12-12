// Run from repository root with Node 24 and --import tsx. Never accept a state or socket path.
import assert from "node:assert/strict";
import { execFileSync, fork } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, stat } from "node:fs/promises";
import { cpus } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";
import { FleetProjection } from "../src/broker/fleet-projection.js";
import type { BrokerServerOptions } from "../src/broker/server/options.js";
import { SessionCatalog } from "../src/orchestration/session/session-catalog.js";
import type { RuntimeSession, SessionRegistryOptions } from "../src/orchestration/session/session-registry-ports.js";
import { InstructionStore } from "../src/persistence/instruction-store.js";
import { SessionStore } from "../src/persistence/session-store.js";
import { composeStrigoiEvidence } from "../src/persistence/strigoi-evidence-runtime.js";
import { WorkerCoordinationStore } from "../src/persistence/worker-coordination-store.js";
import { at, generate, id, instruction, renewal, resident, type Fixture, type Shape } from "./bench-state-fixtures.js";

const rss = () => process.memoryUsage.rss();
const bytes = (value: unknown) => Buffer.byteLength(JSON.stringify(value));
async function timed<T>(work: () => Promise<T>) {
  const start = performance.now();
  const result = await work();
  return { result, ms: performance.now() - start };
}

async function sample(count: number, work: (i: number) => Promise<unknown>) {
  const samplesMs: number[] = [];
  for (let i = 0; i < count; i++) samplesMs.push((await timed(() => work(i))).ms);
  const sorted = [...samplesMs].sort((a, b) => a - b);
  return { samplesMs, meanMs: samplesMs.reduce((a, b) => a + b) / count,
    medianMs: sorted[Math.floor(count / 2)], p95Ms: sorted[Math.ceil(count * 0.95) - 1] };
}

interface Trial { root: string; shape: Shape; fixture: Fixture; broker: boolean }

async function measure({ root, shape, fixture }: Trial) {
  const store = new SessionStore(root);
  const beforeBytes = rss();
  const { result: sessions, ms: loadMs } = await timed(() => store.load());
  const load = { loadMs, beforeBytes, afterBytes: rss(), peakRssBytes: process.resourceUsage().maxRSS * 1024 };
  assert.equal(sessions.length, shape.threads);
  const workers = sessions.length - 2;
  const record = sessions.find(row => row.id === id(2))!;
  assert.equal(record.providerInstructions?.length, 20480);
  const catalog = new SessionCatalog({ store } as unknown as SessionRegistryOptions);
  const runtime = { record } as RuntimeSession;
  await catalog.persist(runtime);
  const initialBytes = (await stat(store.path)).size;
  const persistCalls = 10;
  for (let i = 0; i < persistCalls; i++) await catalog.persist(runtime);
  const bytesPerPersist = ((await stat(store.path)).size - initialBytes) / persistCalls;
  assert.deepEqual((await new SessionStore(root).load()).find(row => row.id === record.id), record);

  // InstructionStore uses ValidatedJournal.append and readSelected on the same instance.
  const mailbox = new InstructionStore(root);
  assert.equal((await mailbox.list()).length, shape.instructions);
  const appendMs: number[] = [], readMs: number[] = [];
  for (let i = 0; i < 5; i++) {
    const row = instruction(shape.instructions + i, workers);
    appendMs.push((await timed(() => mailbox.put(row))).ms);
    const read = await timed(() => mailbox.get(row.id));
    readMs.push(read.ms);
    assert.deepEqual(read.result, row);
  }
  mailbox.close();

  const evidence = composeStrigoiEvidence(root);
  const bindings = await evidence.orchestratorStore.list();
  assert.equal(bindings.length, 1);
  // Prevent a size-triggered checkpoint from shrinking the workload during sampling.
  const coordination = new WorkerCoordinationStore(root, { checkpointBytes: Infinity });
  const cold = await timed(() => coordination.readEvidence());
  const { subjects, events } = cold.result;
  assert.equal(subjects.length, workers);
  assert.equal(events.length, fixture.coordination.events);
  const warm = await sample(5, () => coordination.readEvidence());
  let next = fixture.coordination.rows;
  const change = renewal(next++, workers);
  await coordination.append(change);
  const changed = await timed(() => coordination.readEvidence());
  const updated = change.subjects![0]!;
  assert.deepEqual(changed.result.subjects.find(row => row.subjectId === updated.subjectId), updated);

  await evidence.orchestratorStore.strigoi.compareAndSwap(0, "activate", {
    schemaVersion: 1, revision: 1, desired: "enabled", incarnation: 1, activeGeneration: 1,
    retainedSessionIds: [resident.sessionId], updatedAt: at, activeBinding: resident,
    selection: { provider: "codex", model: "fixture", cwd: resident.cwd },
  });
  // Unpinned worker owned by another controller forces relevance lookup without archive writes.
  let cursor = 0;
  const event = () => evidence.sources.event({ id: id(++cursor, 8), cursor, sessionId: record.id,
    kind: "turn", source: "provider", occurredAt: at, text: "Synthetic turn", data: {} });
  assert((await evidence.orchestratorStore.strigoi.retentionPins()).has(resident.sessionId));
  const firstEvent = await timed(event);
  const warmEvent = await sample(5, event);
  await coordination.append(renewal(next++, workers));
  const afterRenewal = await timed(event);
  assert.equal((await evidence.archive.list()).length, 0);

  const projection = new FleetProjection({
    registry: { list: () => sessions, workerTruth: () => ({
      state: "exited", terminal: true, completedTurns: 1, canonicalTurns: 1, pendingInstructions: 0,
      composerOccupied: false, modalOpen: false, detail: "Synthetic exit",
    }) },
    orchestratorBindings: { list: async () => bindings },
    workerCoordination: { listSubjects: () => subjects },
    fleetProjects: { list: async () => [record.cwd] },
  } as unknown as BrokerServerOptions);
  const full = await timed(() => projection.read());
  assert.equal(full.result.reply.kind, "full");
  const { retained } = full.result;
  assert.equal(retained.snapshot.threads.length, shape.threads);
  const idle = () => projection.read(retained.version, retained);
  const reply = (await idle()).reply;
  assert.equal(reply.kind, "unchanged");
  const idleTiming = await sample(25, idle);
  return {
    sessionStore: load, sessionCatalog: { persistCalls, bytesPerPersist },
    validatedJournal: { appendMs, readAfterOwnAppendMs: readMs },
    readEvidence: { coldMs: cold.ms, warm, afterRenewalMs: changed.ms },
    strigoiEvent: { coldMs: firstEvent.ms, warm: warmEvent, afterRenewalMs: afterRenewal.ms },
    fleet: { fullMs: full.ms, fullBytes: bytes(full.result.reply), idle: idleTiming, idleBytes: bytes(reply) },
  };
}

async function host(root: string) {
  const socket = join(root, "broker.sock");
  const start = performance.now();
  const { runBroker } = await import("../src/broker/main.js");
  const { RpcClient } = await import("../src/client/rpc-client.js");
  await runBroker(socket, root);
  const client = await RpcClient.connect(socket);
  try {
    const status = await client.request("broker.status", {}) as { healthy: boolean; pid: number };
    assert(status.healthy && status.pid === process.pid);
    const readyMs = performance.now() - start;
    const readyRssBytes = rss();
    const idleStart = performance.now(), cpu = process.cpuUsage();
    await sleep(60_000);
    const { user, system } = process.cpuUsage(cpu);
    const idleMs = performance.now() - idleStart;
    return { readyMs, readyRssBytes, idleMs, cpuPercent: (user + system) / (idleMs * 10),
      idleRssBytes: rss(), peakRssBytes: process.resourceUsage().maxRSS * 1024 };
  } finally {
    try { await client.request("broker.shutdown", {}); } finally { client.close(); }
  }
}

async function run() {
  const { values } = parseArgs({ options: {
    small: { type: "boolean" }, broker: { type: "boolean" },
    threads: { type: "string" }, snapshots: { type: "string" }, "coordination-mib": { type: "string" },
    instructions: { type: "string" }, bindings: { type: "string" },
  } });
  const shape: Shape = {
    threads: Number(values.threads ?? (values.small ? 30 : 600)),
    snapshots: Number(values.snapshots ?? (values.small ? 100 : 10_000)),
    coordinationMiB: Number(values["coordination-mib"] ?? (values.small ? 2 : 300)),
    instructions: Number(values.instructions ?? (values.small ? 100 : 10_000)),
    bindings: Number(values.bindings ?? (values.small ? 20 : 1000)),
  };
  for (const [key, value] of Object.entries(shape)) assert(Number.isSafeInteger(value) && value > 0, key);
  assert(shape.threads >= 3 && shape.snapshots >= shape.threads, "Require snapshots >= threads >= 3");
  const broker = values.broker ?? false;
  const root = await mkdtemp("/tmp/cd-growth-");
  try {
    const start = performance.now();
    const fixture = await generate(root, shape);
    const generationMs = performance.now() - start;
    // Fresh process isolates maxRSS and CPU. No inherited provider, telemetry or broker settings.
    const child = fork(new URL(import.meta.url), ["--measure"], {
      execArgv: ["--import", "tsx"], env: { HOME: root, TMPDIR: root, PATH: "/usr/bin:/bin", XDG_STATE_HOME: root },
      stdio: ["ignore", "inherit", "inherit", "ipc"],
    });
    let metrics: unknown;
    child.on("message", value => { metrics = value; });
    const finished = once(child, "close");
    child.send({ root, fixture, shape, broker } satisfies Trial);
    const [code, signal] = await finished;
    assert(code === 0 && metrics, `Measurement failed: ${signal ?? code}`);
    const head = execFileSync("git", ["rev-parse", "HEAD"], { encoding: "utf8" }).trim();
    console.log(JSON.stringify({ head, node: process.version, platform: process.platform, arch: process.arch,
      cpu: cpus()[0]?.model, mode: broker ? "broker" : "in-process", shape, fixture, generationMs,
      elapsedMs: performance.now() - start, metrics }, null, 2));
  } finally { await rm(root, { recursive: true, force: true }); }
}

if (process.argv[2] === "--measure" && process.send) {
  const [trial] = await once(process, "message") as [Trial];
  try {
    process.send(trial.broker ? await host(trial.root) : await measure(trial));
    process.disconnect?.();
  } catch (error) {
    console.error(error);
    process.exit(1);
  }
} else {
  delete process.env.CYBERDECK_INSTRUCTION_INDEX;
  await run();
}
