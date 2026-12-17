// Run with node --import tsx. No server constructor or socket is used.
// The real TS request dispatcher writes JSONL to the recording sink below.
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { BrokerServer } from "../../../../../src/broker/server.js";
import { SessionRegistry } from "../../../../../src/broker/session-registry.js";
import { WorkerCoordinationService } from "../../../../../src/broker/worker-coordination.js";
import { BrokerRuntimeConfigSchema } from "../../../../../src/config.js";
import { WorkerExecutionService } from "../../../../../src/orchestration/worker-execution-service.js";
import { WorkerExecutionStore } from "../../../../../src/persistence/worker-execution-store.js";
import { HostExecutor } from "../../../../../src/runtime/execution/host-executor.js";
import type { SessionRuntime, SessionRuntimeExitListener, SessionRuntimeOutputListener } from "../../../../../src/domain/session-runtime.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import { WorkerBudgetDeclarationSchema } from "../../../../../src/domain/worker-budget.js";
import { LocalWorkerControlService } from "../../../../../src/orchestration/local-worker-control-service.js";
import { ModalAnswerPolicy } from "../../../../../src/orchestration/modal-answer-policy.js";
import { FleetDetachStore } from "../../../../../src/persistence/fleet-detach-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { ModalAnswerGrantStore } from "../../../../../src/persistence/modal-answer-grant-store.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { WorkerCoordinationStore } from "../../../../../src/persistence/worker-coordination-store.js";
import { CodexProviderAdapter } from "../../../../../src/providers/codex.js";
import { WorkerTurnObservationAdapter } from "../../../../../src/runtime/worker-turn-observation-adapter.js";

const root = await mkdtemp(join(tmpdir(), "rt-session-io-"));
const workerId = "00000000-0000-4000-8000-000000000123";
const clientId = "00000000-0000-4000-8000-000000000124";
const script = fileURLToPath(new URL("../../fixtures/rt-session-io.sh", import.meta.url));
const now = () => "2026-12-01T10:00:00.000Z";
let counter = 500;
const idFactory = () => "10000000-0000-4000-8000-" + String(++counter).padStart(12, "0");
const replace = (s: string) => s.replaceAll(script, "@SCRIPT@").replaceAll(root, "@ROOT@")
  .replace(/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}/gu, "@UUID@")
  .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/gu, "@TIME@");
const rows = async (path: string) => (await readFile(join(root, path), "utf8"))
  .split("\n").filter(Boolean).map(replace);
const delay = (n: number) => new Promise(resolve => setTimeout(resolve, n));

try {
  let output!: SessionRuntimeOutputListener;
  let exit!: SessionRuntimeExitListener;
  let replay = Buffer.from("Fixture ready\r\n");
  const launch = () => ({ executable: "/bin/sh", args: [script], cwd: root, env: {} });
  const factory = (): SessionRuntime => ({
      pid: 43210, recoveryProcessGroup: 43210, snapshot: () => replay,
      write(data) { replay = Buffer.concat([replay, data]); output(data); },
      resize() {}, kill() {}, onOutput(f) { output = f; return () => {}; },
      onExit(f) { exit = f; return () => {}; },
  });
  const executions = new WorkerExecutionService(await WorkerExecutionStore.open(root), { host: new HostExecutor(factory) });
  const registry = new SessionRegistry({
    config: BrokerRuntimeConfigSchema.parse({}), store: new SessionStore(root),
    transcripts: new ThreadTranscriptStore(root), journal: new Journal(root),
    workerTurnObservation: new WorkerTurnObservationAdapter(),
    adapters: { codex: { id: "codex", buildLaunchSpec: launch, buildResumeSpec: launch,
      submitInput: CodexProviderAdapter.prototype.submitInput } },
    executions, sessionRuntimeFactory: factory,
  });
  await registry.ready();
  const store = new WorkerCoordinationStore(root, { idFactory, now });
  const budgets = new WorkerCoordinationService({ store, idFactory, now });
  await budgets.initialize();
  let worker: SessionRecord | undefined;
  let update!: (id: string) => void;
  const localWorkerControl = new LocalWorkerControlService({
    budgets, now,
    registry: {
      list: () => worker ? [worker] : [],
      workerTruth: () => ({ terminal: false, state: "working", detail: "Provider turn in flight" }) as never,
      async stop(id) { await registry.stop(id); }, onSessionUpdate(listener) { update = listener; return () => {}; },
    },
  });
  const modalAnswerGrants = new ModalAnswerGrantStore(root, {
    canonicalize: async path => path, now, idFactory,
  });
  const options = { registry, fleetDetaches: new FleetDetachStore(root), localWorkerControl, modalAnswerGrants };
  const server = Object.assign(Object.create(BrokerServer.prototype), { options, fleetConnections: new Set() });
  server.methodContext = server;
  function peer(id: string) {
    const frames: string[] = [];
    const context = { id, attachments: new Map(), socket: {
      destroyed: false, writableLength: 0,
      write(buffer: Buffer) { frames.push(buffer.toString()); return false; },
    }};
    const call = async (method: string, params: unknown) => {
      await server.handleFrame(context, { type: "request", id: 1, method, params });
      const i = frames.findIndex(s => JSON.parse(s).type === "response");
      if (i < 0) throw new Error("Missing " + method);
      return frames.splice(i, 1)[0]!;
    };
    return { frames, context, call };
  }
  const main = peer(clientId);
  const watch = peer(idFactory());
  const other = peer(idFactory());
  const bad = [];
  for (const [method, params] of [
    ["session.attach", {sessionId: "x", detachIdentity: " \t "}],
    ["session.watch", {sessionId: 2, detachIdentity: false}],
    ["session.watch", {sessionId: workerId, detachIdentity: "𐀀".repeat(201)}],
    ["session.detach", null], ["session.submit", {message:""}],
    ["session.send", {}], ["session.send", {sessionId: workerId, data: null}],
    ["modal.answers", {root:"", enabled:42}], ["modal.answers", false],
    ["local.worker.v1.subscribe", {schemaVersion:2, unknown:true}],
    ["local.worker.v1.command", null], ["local.worker.v1.command", {}],
    ["local.worker.v1.command", {action:"stop", mutationId:"   ", extra:1, amount:7}],
    ["local.worker.v1.command", {action:"extend-budget", expectedRevision:0.1, amount:0}],
    ["local.worker.v1.command", {action:"reduce-budget", expectedRevision:1e17, amount:"1"}],
  ] as const) {
    const frame = await main.call(method,params);
    if (JSON.parse(frame).error.code !== "INVALID_REQUEST") throw new Error(frame);
    bad.push({method,params,frame});
  }

  const localAck = replace(await other.call("local.worker.v1.subscribe", {schemaVersion:1}));
  update(workerId);
  const telemetry = replace(other.frames.shift()!);
  await other.call("local.worker.v1.unsubscribe", {schemaVersion:1});
  await other.call("local.worker.v1.subscribe", {schemaVersion:1});
  for(let i=0;i<4;i++) update(workerId);
  if (other.frames.length !== 1) throw new Error("Missing immediate telemetry");
  await delay(155);
  const burst = other.frames.splice(0).map(replace);
  if (burst.length !== 2) throw new Error("Expected immediate and coalesced telemetry");
  await other.call("local.worker.v1.unsubscribe", {schemaVersion:1});
  const started = JSON.parse(await main.call("session.start", {
    provider:"codex", cwd:root, detached:true, sandbox:"read-only",
  }));
  if (!started.ok) throw new Error(JSON.stringify(started));
  const sessionId = started.result.id;
  const id = {sessionId};
  const fleetAck = await other.call("fleet.subscribe", null);
  const attached = JSON.parse(await main.call("session.attach", {...id,detachIdentity:"  user  "}));
  if (!attached.ok) throw new Error(JSON.stringify(attached));
  const watched = JSON.parse(await watch.call("session.watch", {...id,detachIdentity:"watcher"}));
  const busy = await other.call("session.attach", id);
  const refused = await other.call("session.send", {...id,data:"QQ=="});
  const readOnly = await watch.call("session.submit", {...id,message:"x"});
  const sent = await main.call("session.send", {...id,data:"aG Vs!bG8"});
  const submitted = await main.call("session.submit", {...id,message:"Standby."});
  await delay(155);
  // Slow disk can split launch readiness and input over two timer windows.
  // Drain both before testing the explicit 64 KiB high-water boundary.
  const ready = other.frames.splice(0);
  const invalidation = ready[0];
  if (!invalidation || JSON.parse(invalidation).type !== "fleet-invalidated" ||
      ready.some(frame => frame !== invalidation)) throw new Error(JSON.stringify(ready));
  other.context.socket.writableLength = 65536;
  server.invalidateFleet(other.context);
  await delay(155);
  if (other.frames.length) throw new Error("TS sent invalidation to a backed up peer");
  await other.call("fleet.unsubscribe", {});
  const detached = await main.call("session.detach", id);
  worker = started.result;
  await watch.call("session.detach",id);
  await watch.call("session.watch",id);
  const stopped = await watch.call("local.worker.v1.command", {
    schemaVersion:1, action:"stop", mutationId:" stop ", reason:" End ", workerId:sessionId,
  });
  if (!JSON.parse(stopped).ok) throw new Error(stopped);
  exit(0,0);
  for (let i=0;i<100 && watch.frames.length<3;i++) await delay(10);
  if (watch.frames.length!==3) throw new Error(JSON.stringify(watch.frames));
  const io = {attached:replace(JSON.stringify(attached.result)), watched:replace(JSON.stringify(watched.result)),
    busy,refused,readOnly,sent,submitted,detached,stopped:replace(stopped),fleetAck,invalidation,localAck,telemetry,burst,
    pushes:watch.frames.map(replace), detach:await rows("ui/fleet-detaches.jsonl"),
    events:(await rows("events.jsonl")).filter(line=>/session\.(?:attached|detached|input)/u.test(line)),
    prompts:(await rows("threads/semantic-transcript.jsonl")).filter(line=>line.includes('"kind":"prompt"'))};
  replay = Buffer.from("Fixture ready\r\n");
  const second = JSON.parse(await main.call("session.start", {
    provider:"codex", cwd:root, detached:true, sandbox:"read-only",
  }));
  await main.call("session.attach",{sessionId:second.result.id});
  main.frames.length = 0;
  watch.frames.length = 0;
  const again = {sessionId:second.result.id};
  await watch.call("session.watch",again);
  await watch.call("session.attach",again);
  await main.call("session.watch",again);
  output(Buffer.from("A\n"));
  const overlapping = [main.frames.splice(0).map(replace),watch.frames.splice(0).map(replace)];
  await watch.call("session.detach",again);
  await main.call("session.attach",again);
  output(Buffer.from("API Error: 401 authentication_error\n"));
  const failure = main.frames.map(replace);
  if (failure.length!==2) throw new Error(JSON.stringify(failure));
  exit(0,0);
  const decode = ["", "aG Vs!bG8", "_/+!", "QUJD=Z", "Q", "QŁ+_- /", "Zg", "Zx==", "QQ😀ZZ"].map(data=>
    [data,Buffer.from(data,"base64").toString("hex")]);
  const grants = [];
  const policy = new ModalAnswerPolicy({grants:modalAnswerGrants, probe:{
    async gitCommonDirectory() {return "/project/.git";}, async primaryWorktree(){return undefined;},
  }, canonicalize:async p=>p});
  const decisions = [];
  for (const enabled of [undefined,true,true,false,false]){
    grants.push(await main.call("modal.answers",{root:"/project",enabled}));
    if (![1,2].includes(grants.length)) continue;
    for (const [kind,answer] of [["login"],["hook-review"],["hook-review","trust-hooks"],
      ["hook-review","continue-without-hooks"],["workspace-trust","trust"]] as const){
      decisions.push({kind,answer,decision:await policy.evaluate({cwd:"/project/sub",kind,answer})});
    }
  }
  const grantPath="orchestration/modal-answer-grants.jsonl";
  const modal={grants:grants.map(replace),decisions,rows:await rows(grantPath)};

  worker = {...started.result, id:workerId};
  const actor={controllerId:"owner",familyId:"owner",scope:{kind:"fleet" as const,scopeId:"local"}};
  await budgets.registerSubject({mutationId:"seed",actor,subjectId:workerId,lifecycle:"working",
    origin:{creatorControllerId:"owner",taskId:workerId,threadId:workerId,createdAt:now()},
    resources:{sessionId:workerId,eventStreamId:"stream"},reason:"fixture",
    budget:WorkerBudgetDeclarationSchema.parse({resource:"weekly",allocation:{unit:"percent",amount:40}})});
  const seed = await readFile(store.path,"utf8");
  const base={schemaVersion:1,workerId,reason:"  more  ",mutationId:" adjust ",expectedRevision:1,
    action:"extend-budget",amount:5.25};
  const commands=[];
  for(const params of [base,base,{...base,amount:1},
    {...base,mutationId:"conflict"},{...base,mutationId:"high",expectedRevision:2,amount:99},
    {...base,mutationId:"low",expectedRevision:2,action:"reduce-budget",amount:50},
    {...base,mutationId:"reduce",expectedRevision:2,action:"reduce-budget",amount:10}]){
    commands.push({params,frame:await main.call("local.worker.v1.command",params)});
  }
  localWorkerControl.close();
  const ledger=(await rows("orchestration/worker-coordination-v1.jsonl")).slice(1);
  const modes:Record<string,string>={};
  for(const name of ["events.jsonl","ui","ui/fleet-detaches.jsonl","orchestration",grantPath,"orchestration/worker-coordination-v1.jsonl"]){
    modes[name]=((await stat(join(root,name))).mode & 0o777).toString(8);
  }
  await writeFile(new URL("expected.json",import.meta.url),JSON.stringify({io,bad,decode,overlapping,failure,modal,seed,commands,ledger,modes},null,2)+"\n");
} finally {
  await rm(root,{recursive:true,force:true});
}
