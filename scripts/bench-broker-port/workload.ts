import { setTimeout as sleep } from "node:timers/promises";
import { id } from "../bench-state-fixtures.js";
import { idle, latencyMs, sample, unsupported, type Unsupported } from "./metrics.js";
import { openClient, Rejected, type Client } from "./wire.js";

const actor = { actorSessionId: id(0) };
const worker = { sessionId: id(2) };
const runId = id(1, 9);
export const postLoadSeconds = 30;
export const writeMethod = "session.rename";
export const mix = [
  "broker.status", "thread.list", "session.list", "fleet.snapshot",
  "agent.thread.list", "agent.worker.events", "agent.notifications.read",
];

// Use the same synthetic identities as generate(). No acknowledgement, subscription,
// provider discovery, or orchestrator.get (which can resume the saved session).
export function reads(home: string): Record<string, object> {
  return {
    "broker.status": {},
    "thread.list": {},
    "session.list": {},
    "fleet.snapshot": {},
    "agent.thread.list": actor,
    "agent.worker.events": { ...actor, view: "all" },
    "agent.notifications.read": actor,
    "thread.read": worker,
    "thread.changes": {},
    "session.launchRecord": worker,
    "session.snapshot": worker,
    "local.worker.v1.snapshot": { schemaVersion: 1 },
    "scout.egress": { root: home },
    "modal.answers": { root: home },
    "fleet.preferences": {},
    "fleet.folderDispositions": {},
    "fleet.visit": {},
    "fleet.nvimLayout": {},
    "fleet.workerCoordination": {},
    "fleet.orchestratorOwnership": {},
    "fleet.projects": {},
    "orchestrator.fableWorkers": { cwd: home, scope: "fleet" },
    "orchestrator.peerCreate": { cwd: home, scope: "fleet" },
    "orchestrator.cavemanWorkers": {},
    "agent.actor.describe": actor,
    "agent.orchestrator.inspect": { ...actor, targetSessionId: id(1) },
    "agent.thread.read": { ...actor, ...worker },
    "agent.scout.read": { ...actor, ...worker, artifact: "card" },
    "agent.notifications.peek": actor,
    "agent.notifications.configure": { ...actor, policy: {} },
    "agent.instruction.list": { targetSessionId: worker.sessionId },
    "agent.workflow.list": actor,
    "agent.workflow.changes": { ...actor, runId },
    "workflow.list": {},
    "activity.read": { runId },
    "activity.readSession": worker,
    "execution.health": {},
    "telemetry.health": {},
    "activity.health": {},
    "job.get": { jobId: runId },
    "job.list": {},
    "job.reportBacks": {},
    "control.queue": {},
    "control.budget": {},
    "control.reconciliation": {},
    "strigoi.inspect": {},
    "strigoi.legacyRetirementInspect": {},
    "agent.strigoi.read": {
      actorSessionId: id(1), packet: { artifactId: runId, coverageId: runId, sha256: "0".repeat(64) },
    },
  };
}

export interface Settings {
  idleSeconds: number;
  latencyCalls: number;
  loadClients: number;
  loadSeconds: number;
}

async function timed(client: Client, method: string, params: object) {
  const start = performance.now();
  try {
    const result = await client.request(method, params);
    return { ms: performance.now() - start, result };
  } catch (error) {
    if (error instanceof Rejected) throw error;
    throw new Error(method + ": " + String(error), { cause: error });
  }
}

// A stub or a broker reading the wrong directory can answer quickly with an empty list.
// Check the first reply outside the timer before including these methods in the load mix.
function checkFixture(method: string, value: unknown, threads: number) {
  const reply = value as { snapshot?: { threads?: unknown[] }; total?: number; events?: unknown[]; notifications?: unknown[] } | null;
  if (method === "thread.list" || method === "session.list") {
    if (!Array.isArray(value) || value.length !== threads || !value.some(r => r?.id === worker.sessionId)) {
      throw new Rejected("Expected " + threads + " fixture sessions including " + worker.sessionId);
    }
  } else if (method === "fleet.snapshot" && reply?.snapshot?.threads?.length !== threads) {
    throw new Rejected("Expected a full Fleet snapshot of " + threads + " threads");
  } else if (method === "agent.thread.list" && reply?.total !== threads - 1) {
    throw new Rejected("Expected " + (threads - 1) + " visible fixture threads");
  } else if (method === "agent.worker.events" && !reply?.events?.length) {
    throw new Rejected("Expected seeded worker events");
  } else if (method === "agent.notifications.read" && !Array.isArray(reply?.notifications)) {
    throw new Rejected("Expected a notification page");
  }
}

export async function sequential(client: Client, methods: Record<string, object>, calls: number, threads: number) {
  const latency: Record<string, ReturnType<typeof latencyMs> | Unsupported> = {};
  for (const [method, params] of Object.entries(methods)) {
    const samples = [];
    try {
      for (let i = 0; i < calls; i++) {
        const { ms, result } = await timed(client, method, params);
        if (i === 0) checkFixture(method, result, threads);
        samples.push(ms);
        if (method === "agent.thread.read" && result && typeof result === "object" && "nextCursor" in result) {
          Object.assign(params, { afterCursor: result.nextCursor });
        }
      }
      latency[method] = latencyMs(samples);
    } catch (error) {
      if (!(error instanceof Rejected)) throw error;
      latency[method] = unsupported("call " + (samples.length + 1) + ": " + error.message);
    }
  }
  return latency;
}

export async function writes(client: Client, calls: number) {
  const start = performance.now(), samples = [];
  try {
    for (let i = 0; i < calls; i++) {
      const name = "Synthetic rename " + String(i).padStart(8, "0");
      const { result, ms } = await timed(client, writeMethod, { ...worker, name });
      if (!result || typeof result !== "object" || !("name" in result) || result.name !== name
          || !("id" in result) || result.id !== worker.sessionId) {
        return unsupported("session.rename did not confirm the requested session and name");
      }
      samples.push(ms);
    }
    const elapsedMs = performance.now() - start;
    return { calls, elapsedMs, callsPerSec: calls * 1000 / elapsedMs, latencyMs: latencyMs(samples) };
  } catch (error) {
    if (!(error instanceof Rejected)) throw error;
    return unsupported(writeMethod + " call " + (samples.length + 1) + ": " + error.message);
  }
}

async function load(path: string, pid: number, methods: Record<string, object>, active: string[],
                    settings: Settings, signal: AbortSignal) {
  if (!active.length) return unsupported("No supported load methods");
  const clients: Client[] = [];
  let running = true;
  const sampler = new AbortController();
  try {
    for (let i = 0; i < settings.loadClients; i++) clients.push(await openClient(path, signal));
    const samples: number[] = [];
    let issued = 0, peakRssKiB = 0, readings = 0;
    const start = performance.now(), deadline = start + settings.loadSeconds * 1000;
    async function monitor() {
      while (running) {
        const reading = await sample(pid);
        peakRssKiB = Math.max(peakRssKiB, reading.rssKiB);
        readings++;
        await sleep(250, undefined, { signal: sampler.signal }).catch(error => {
          if (!sampler.signal.aborted) throw error;
        });
      }
    }
    async function drive(client: Client) {
      while (running && performance.now() < deadline) {
        const method = active[issued++ % active.length]!;
        try {
          const { ms } = await timed(client, method, methods[method]!);
          samples.push(ms);
        } catch (error) {
          if (error instanceof Rejected) throw new Rejected(method + ": " + error.message);
          throw error;
        }
      }
    }
    // Stop issuing at the deadline, then charge the drain time to throughput too.
    const [elapsedMs] = await Promise.all([
      Promise.all(clients.map(drive)).then(() => {
        running = false;
        sampler.abort();
        return performance.now() - start;
      }),
      monitor(),
    ]);
    return {
      calls: samples.length, elapsedMs, callsPerSec: samples.length * 1000 / elapsedMs,
      latencyMs: latencyMs(samples), peakRssKiB, readings,
    };
  } catch (error) {
    if (!(error instanceof Rejected)) throw error;
    return unsupported(error);
  } finally {
    running = false;
    sampler.abort();
    for (const client of clients) client.close();
  }
}

export async function measure(path: string, home: string, pid: number, settings: Settings, threads: number, signal: AbortSignal) {
  const methods = reads(home);
  console.error("Sampling idle broker tree, PID", pid);
  const baseline = await idle(pid, settings.idleSeconds, signal);
  console.error("Measuring sequential latency");
  const reader = await openClient(path, signal);
  const latency = await sequential(reader, methods, settings.latencyCalls, threads).finally(() => reader.close());
  const loadMethods = mix.filter(method => !("unsupported" in latency[method]!));
  console.error("Loading with", settings.loadClients, "clients:", loadMethods.join(", "));
  const loaded = await load(path, pid, methods, loadMethods, settings, signal);
  console.error("Waiting", postLoadSeconds, "seconds before sampling post-load RSS");
  await sleep(postLoadSeconds * 1000, undefined, { signal });
  const postLoad = "unsupported" in loaded ? loaded : { rssKiB: (await sample(pid)).rssKiB };
  console.error("Measuring writes with", writeMethod);
  const writer = await openClient(path, signal);
  const journal = await writes(writer, settings.latencyCalls).finally(() => writer.close());
  return {
    idle: baseline, latency, loadMethods, load: loaded, postLoad, writes: journal,
    ptyIngest: unsupported("Synthetic exited threads have no provider PTY"),
  };
}
