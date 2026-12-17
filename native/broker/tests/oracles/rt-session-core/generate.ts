// node --import tsx native/broker/tests/oracles/rt-session-core/generate.ts
// The TS process boundary is an in-memory replay. All stores are private.
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { SessionRegistry } from "../../../../../src/broker/session-registry.js";
import { sessionMethods } from "../../../../../src/broker/server/session-methods.js";
import { WorkerTurnObservationAdapter } from "../../../../../src/runtime/worker-turn-observation-adapter.js";
import { BrokerRuntimeConfigSchema } from "../../../../../src/config.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { WorkerExecutionService } from "../../../../../src/orchestration/worker-execution-service.js";
import { WorkerExecutionStore } from "../../../../../src/persistence/worker-execution-store.js";
import { HostExecutor } from "../../../../../src/runtime/execution/host-executor.js";
import type { SessionRuntime, SessionRuntimeExitListener } from "../../../../../src/domain/session-runtime.js";

const root = await mkdtemp(join(tmpdir(), "rt-core-oracle-"));
try {
  const script = fileURLToPath(new URL("../../fixtures/rt-session-core.sh", import.meta.url));
  const projects = join(root, "projects");
  const dir = join(projects, root.replace(/[^A-Za-z0-9-]/gu, "-"));
  await mkdir(dir, { recursive: true });
  const transcripts = new ThreadTranscriptStore(root, { claudeProjectsDirectory: projects });
  const store = new SessionStore(root);
  const exits = new Set<SessionRuntimeExitListener>();
  const launch = () => ({ executable: "/bin/sh", args: [script], cwd: root, env: { TRANSCRIPT: "fixture" } });
  const factory = (): SessionRuntime => ({
      pid: 43210, recoveryProcessGroup: 43210, snapshot: () => Buffer.from("Fixture ready\r\n❯ \r\nauto mode on (shift+tab to cycle)\r\n"),
      write() {}, resize() {}, kill() {}, onOutput: () => () => {},
      onExit(listener) { exits.add(listener); return () => { exits.delete(listener); }; },
  });
  const executions = new WorkerExecutionService(await WorkerExecutionStore.open(root), { host: new HostExecutor(factory) });
  const registry = new SessionRegistry({
    workerTurnObservation: new WorkerTurnObservationAdapter(),
    config: BrokerRuntimeConfigSchema.parse({}), store, transcripts, journal: new Journal(root),
    adapters: { claude: { id: "claude", buildLaunchSpec: launch, buildResumeSpec: launch } },
    executions, sessionRuntimeFactory: factory,
  });
  await registry.ready();
  const request = async (method: string, params: unknown) =>
    sessionMethods[method]!({ options: { registry } } as never, {} as never, { params } as never);
  const started = await request("session.start", {
    provider: "claude", cwd: root, detached: true, sandbox: "read-only", ignored: true,
  }) as { id:string };
  const id = started.id;
  const raw = await readFile(script, "utf8");
  const lines = [...raw.matchAll(/'(\{[^'\n]+\})'/gu)].map(match => match[1]);
  if (lines.length !== 2) throw new Error("Missing shell fixture frames");
  await writeFile(join(dir, id + ".jsonl"), lines.join("\n") + "\n");
  await registry.readyForInstruction(id);
  const ledger = await transcripts.readCompletionLedger(id);
  if (ledger.completedTurns !== 1) throw new Error("TS did not reconcile the fixture");
  const stopped = await request("session.stop", {sessionId:id});
  for (const listener of [...exits]) listener(0, 0);
  for (let n = 0; n < 100; n++) {
    await new Promise(resolve => setTimeout(resolve, 10));
    if ((await store.load()).at(-1)?.exitCode === 0) break;
  }
  const launchHash = createHash("sha256").update(JSON.stringify((started as { launchRecord?: unknown }).launchRecord)).digest("hex");
  const normalized = (value: unknown) => JSON.stringify(value)
    .replaceAll(launchHash, "@LAUNCH_HASH@")
    .replaceAll(root, "@ROOT@").replaceAll(script, "@SCRIPT@")
    .replaceAll(id, "@SESSION@").replaceAll("43210","12345")
    .replace(/[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}/gu, "@UUID@")
    .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/gu, "@TIME@");
  const rows = async (path:string) => (await readFile(join(root,path),"utf8")).trimEnd().split("\n").map(line=>normalized(JSON.parse(line)));
  const sessions = await rows("sessions/catalog.jsonl");
  const refusals = [];
  for (const [method,params] of [
    ["session.start", {}],
    ["session.start",{provider:"Bad",cwd:"relative",parentSessionId:"no",projectRoot:"none",imageAttachments:["./a"]}],
    ["session.start",{provider:"claude",cwd:"/tmp",sandbox:"wrong",detached:2,workspace:{provisioning:"external",branch:"-wrong..",baseRef:"-bad name"}}],
    ["session.startWithPrompt",{provider:"claude",cwd:"/tmp",detached:true,sandbox:"read-only",initialPrompt:""}],
    ["session.stopOne",{sessionId:"not-a-uuid"}],
    ["session.stop", {sessionId:42}],
    ["session.resume", {}],
  ] as const) {
    try { await request(method,params); } catch(error) {
      if (!(error instanceof Error) || error.name !== "ZodError") throw error;
      refusals.push({method,params,message:error.message});
      continue;
    }
    throw new Error("Fixture should have been rejected by " + method);
  }
  const modes: Record<string, string> = {};
  for (const path of ["sessions", "sessions/catalog.jsonl", "events.jsonl", "threads", "threads/semantic-transcript.jsonl",
    "threads/turn-ledgers", "threads/turn-ledgers/@SESSION@.json"]) {
    const info = await stat(join(root, path.replace("@SESSION@", id)));
    modes[path] = (info.mode & 0o777).toString(8);
  }
  const expected = {
    refusals, modes, catalog: sessions,
    started: normalized(started), stopped:normalized(stopped),
    first: sessions[0], final: normalized((await store.load()).at(-1)),
    events: await rows("events.jsonl"), thread: await rows("threads/semantic-transcript.jsonl"),
    ledger: await rows("threads/turn-ledgers/" + id + ".json"),
  };
  await writeFile(new URL("expected.json", import.meta.url), JSON.stringify(expected,null,2)+"\n");
} finally {
  await rm(root,{recursive:true,force:true});
}
