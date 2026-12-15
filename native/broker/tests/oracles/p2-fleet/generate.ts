// Run from the checkout with node --import tsx native/broker/tests/oracles/p2-fleet/generate.ts.
// No server, provider, real session or user profile is opened.
import { mkdtemp, mkdir, writeFile, rm, readFile, readdir, stat, appendFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { ZodError } from "zod";
import { WorkerExecutionStore } from "../../../../../src/persistence/worker-execution-store.js";
import { WorkerExecutionService } from "../../../../../src/orchestration/worker-execution-service.js";
import { SessionRegistry } from "../../../../../src/broker/session-registry.js";
import { sessionMethods } from "../../../../../src/broker/server/session-methods.js";
import { fleetMethods } from "../../../../../src/broker/server/fleet-methods.js";
import { BrokerRuntimeConfigSchema } from "../../../../../src/config.js";
import { SessionRecordSchema, type SessionRecord } from "../../../../../src/domain/session.js";
import { retainStartupThreads } from "../../../../../src/orchestration/startup-thread-retention.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { WorkerLedgerStore } from "../../../../../src/persistence/worker-ledger-store.js";
import { ScoutReportStore } from "../../../../../src/persistence/scout-report-store.js";
import { ExecutionTranscriptStore } from "../../../../../src/persistence/execution-transcript-store.js";
import { FleetPreferenceStore } from "../../../../../src/persistence/fleet-preference-store.js";
import { FleetDetachStore } from "../../../../../src/persistence/fleet-detach-store.js";
import { WorkerTurnObservationAdapter } from "../../../../../src/runtime/worker-turn-observation-adapter.js";
import { ContainerNativeSource } from "../../../../../src/runtime/activity/container-native-source.js";

const here = dirname(fileURLToPath(import.meta.url));
const id = (n: number) => "10000000-0000-4000-8000-" + n.toString().padStart(12, "0");
const target = id(1), other = id(2), parent = id(3);
const time = "2099-01-01T00:00:00.000Z";
const old = "2001-01-01T00:00:00.000Z";
const options = { now: () => time, idFactory: () => id(90) };
function record(n: number, patch: Partial<SessionRecord> = {}) {
  return SessionRecordSchema.parse({
    id: id(n), provider: "codex", cwd: "/tmp/fixture", kind: "worker", executor: "host",
    detached: true, sandbox: "read-only", name: "First 🦀", displayOrder: n,
    createdAt: time, updatedAt: time, executionState: "exited", attachmentState: "detached",
    pid: 88, exitCode: 0, childIds: [], attentionState: "done",
    providerInstructions: "保持\n🦀\ud800", launchRecord: {
      mode: "launch", transport: "pty", resolvedAt: time, executable: "codex", args: ["--safe"],
      cwd: "/tmp/fixture", cyberdeckEnv: {}, inheritedEnvCount: 0, truncated: false,
    }, ...patch,
  });
}

// Preserve original JSON bytes, including key order and line endings. Only
// UUIDs and clocks produced by a call (never a seed field) are variable.
function stable(body: string) {
  return body.replace(/("(?:eventId|id)":")([0-9a-f-]{36})"/g, (s, key, value) =>
    value.startsWith("10000000-0000-4000-8000-") ? s : key + "<uuid>\"")
    .replace(/("(?:persistedAt|occurredAt|updatedAt)":")(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z)"/g,
      (s, key, value) => value === time || value === old ? s : key + "<now>\"");
}
type Item = { path: string, mode: number, body?: string };
async function tree(root: string, base = ""): Promise<Item[]> {
  const result: Item[] = [];
  for (const name of (await readdir(join(root, base))).sort()) {
    const path = join(base, name), file = join(root, path);
    const info = await stat(file), mode = info.mode & 0o7777;
    if (info.isDirectory()) result.push({ path, mode }, ...await tree(root, path));
    else result.push({ path, mode, body: stable(await readFile(file, "utf8")) });
  }
  return result;
}
type Call = [string, unknown];
const edits: Call[] = [
  ["session.rename", { sessionId: target, name: " \t 新\u00a0  name\udfff\n ", ignored: true }],
  ["session.togglePin", { sessionId: target }],
  ["session.reorder", { sessionId: target, direction: "up" }],
  ["session.reorder", { sessionId: target, direction: "down" }],
  ["session.project.set", { sessionId: other, projectRoot: "/project/root" }],
  ["session.project.set", { sessionId: target, projectRoot: null }],
  ["session.list", {}],
];
const fleet: Call[] = [
  ["fleet.preference.set", { cwd: "/opt/fleet", profile: { isolation: "worktree", model: "🦀", provider: "custom-1", effort: "max", ignore: true } }],
  ["fleet.folderDisposition.set", { key: "/@orcs", disposition: { expanded: true, collapsed: false, liveHistoryExpanded: true } }],
  ["fleet.nvimLayout.set", { enabled: false }],
  ["fleet.visit.set", { view: "workers" }],
  ["fleet.visit.set", { lifecycleInitialized: true, replies: { x: { latest: "yes", seen: null, generation: 1, canonicalTurns: 3 } },
    lifecycle: { x: { notice: { occurredAt: "now", kind: "failed", generation: 2 }, acknowledgedGeneration: 1, generation: 2 } } }],
  ["fleet.visit.set", { replies: { x: { canonicalTurns: 2, seen: "old", latest: "old", generation: 1 } }, view: "history" }],
  ["fleet.visit.set", { replies: { unicode: { canonicalTurns: 0, latest: "🦀".repeat(301), seen: null } },
    lifecycle: { unicode: { acknowledgedGeneration: 1, generation: 2, notice: { kind: "failed", generation: 2, occurredAt: "🦀".repeat(33) } } } }],
  ["fleet.reattach", { detachIdentity: "🦀".repeat(101) }],
  ["fleet.reattach", { detachIdentity: " operator " }],
  ["fleet.reattach", { detachIdentity: "operator" }],
  ["fleet.reattach", { detachIdentity: "ready" }],
  ["fleet.visit", {}], ["fleet.preferences", {}], ["fleet.folderDispositions", {}], ["fleet.nvimLayout", {}],
];
const errors: Call[] = [
  ["session.rename", { sessionId: "no", name: "  \t " }],
  ["session.rename", { sessionId: target, name: "🦀".repeat(61) }],
  ["session.togglePin", { sessionId: target }], ["session.delete", { sessionId: target }],
  ["session.project.set", { sessionId: other, projectRoot: "notAbsolute" }],
  ["session.project.set", {}], ["session.reorder", { direction: "other" }],
  ["fleet.preference.set", { cwd: "cwd", profile: { provider: "BAD", effort: 2, model: "", isolation: null } }],
  ["fleet.preference.set", { profile: null }], ["fleet.folderDisposition.set", { key: "no", disposition: {} }],
  ["fleet.nvimLayout.set", { enabled: 1 }], ["fleet.reattach", { detachIdentity: "" }],
  ["fleet.visit.set", { view: "attention", lifecycleInitialized: null,
    replies: { x: { latest: 3, canonicalTurns: -1, generation: 0, updatedAt: "yesterday" } },
    lifecycle: { y: { generation: 1.5, notice: { kind: "no" } } } }],
  ["fleet.visit.set", { replies: [], lifecycle: "no" }], ["fleet.visit.set", null],
  ["fleet.visit.set", { replies: { y: { latest: "x".repeat(601), seen: null, canonicalTurns: 1e17 } } }],
];
async function generate(name: string) {
  const root = await mkdtemp(join(tmpdir(), "fleet-oracle-"));
  try {
    const seed = new SessionStore(root, options);
    const detaches = new FleetDetachStore(root, options);
    const transcripts = new ExecutionTranscriptStore(root, {}, new ContainerNativeSource(join(root, "containers")), () => undefined);
    const scoutReports = new ScoutReportStore(root);
    const calls: Call[] = [];
    let executions: WorkerExecutionService | undefined;
    if (name === "edits") {
      await seed.put(record(1)); await seed.put(record(2)); await seed.put(record(3, { kind: "orchestrator" }));
      calls.push(...edits);
    } else if (name === "container") {
      const ref = { brokerId: id(88), executionId: id(89), workerId: target, sessionId: target, generation: 1,
        executor: "orbstack-container" as const, workspaceId: "test", backendId: "isolated" };
      await writeFile(join(root, "execution-broker-id"), ref.brokerId, { mode: 0o600 });
      const executionStore = await WorkerExecutionStore.open(root);
      await executionStore.put({ schemaVersion: 1, ref, request: { executor: ref.executor, profile: "test" }, phase: "stopped", updatedAt: time });
      executions = new WorkerExecutionService(executionStore, {});
      await seed.put(record(1, { executor: ref.executor, execution: ref }));
      calls.push(["session.delete", { sessionId: target }], ["session.list", {}]);
    } else if (name === "recovery") {
      await seed.put(record(1, { executionState: "active", exitCode: null }));
      await seed.put(record(2, { executionState: "cancelled", attentionState: "stopping" }));
    } else if (name === "fleet") {
      await seed.put(record(1));
      await detaches.record("operator", other);
      await detaches.record("ready", target);
      await detaches.record("🦀".repeat(101), other);
      calls.push(...fleet);
    } else if (name === "errors") calls.push(...errors);
    else if (name === "tail" || name === "compact") {
      await seed.put(record(1));
      if (name === "tail") {
        await appendFile(seed.path, '{"schemaVersion":2');
        calls.push(edits[0]!);
      } else {
        for (let n = 0; n < 10; n++) await seed.put(record(1, { name: String(n) }));
      }
    } else {
      const startup = name === "retention";
      await seed.put(record(1, startup ? { updatedAt: old, profile: "scout" }
        : { childIds: [other], parentSessionId: parent, profile: "scout" }));
      await seed.put(record(2, startup ? { updatedAt: old, pinned: true } : { parentSessionId: target }));
      await seed.put(record(3, startup ? { updatedAt: old } : { childIds: [target] }));
      await new WorkerLedgerStore(root).write(target, { completedTurns: 0, canonicalTurns: 0, turns: [], instructionTargets: [] });
      for (const path of ["scouts/" + target + "/card.md", "threads/claude-conversations/" + target + ".json",
        "threads/codex-conversations/" + target + ".json", "containers/native-bindings/" + target + ".json"]) {
        await mkdir(dirname(join(root, path)), { recursive: true, mode: 0o700 });
        await writeFile(join(root, path), "{}", { mode: 0o600 });
      }
      await writeFile(join(root, "threads/semantic-transcript.jsonl"), JSON.stringify({
        id: id(80), cursor: 15, sessionId: target, occurredAt: time, kind: "lifecycle", source: "broker", text: "start", data: {},
      }) + "\n", { mode: 0o600 });
      if (!startup) calls.push(["session.delete", { sessionId: target }], ["session.list", {}]);
    }

    const before = await tree(root);
    const store = new SessionStore(root);
    const answers: unknown[] = [];
    if (name === "compact" || name === "retention") {
      await retainStartupThreads({ catalog: store, scoutReports, claudeBindings: transcripts, protectedSessionIds: new Set([parent]) },
        { maxAgeDays: 7, maxThreads: 200, keepPinned: true }, Date.parse("2026-01-01T00:00:00Z"));
    } else {
      const registry = new SessionRegistry({
        adapters: {}, ...(executions ? { executions } : {}), config: BrokerRuntimeConfigSchema.parse({}), journal: new Journal(root), store, transcripts, scoutReports,
        sessionRuntimeFactory: () => { throw new Error("no runtime"); },
        recoveredSessions: await store.load(), workerTurnObservation: new WorkerTurnObservationAdapter(),
      });
      await registry.ready();
      const options = { registry, fleetPreferences: new FleetPreferenceStore(root), fleetDetaches: new FleetDetachStore(root) };
      const handlers = { ...sessionMethods, ...fleetMethods };
      for (const [method, params] of calls) {
        try {
          const value = await handlers[method]!({ options } as never, {} as never, { params } as never);
          answers.push({ method, params, result: JSON.parse(stable(JSON.stringify(value))) });
        } catch (error) {
          if (name !== "errors" && name !== "container") throw error;
          const code = error instanceof ZodError ? "INVALID_REQUEST" : (error as {code?: string}).code ?? "INTERNAL_ERROR";
          answers.push({ method, params, error: { code, message: (error as Error).message } });
        }
      }
    }
    const after = await tree(root);
    await writeFile(join(here, name + ".json"), JSON.stringify({ before, answers, after }) + "\n");
  } finally { await rm(root, { force: true, recursive: true }); }
}
for (const name of ["edits", "fleet", "delete", "retention", "tail", "compact", "errors", "recovery", "container"]) await generate(name);
