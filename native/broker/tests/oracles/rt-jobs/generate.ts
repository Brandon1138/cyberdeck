// TSX_DISABLE_CACHE=1 node --import tsx native/broker/tests/oracles/rt-jobs/generate.ts
// Real wire handlers and private stores. No provider, Git process, server or socket.
import crypto from "node:crypto";
import { mkdtemp, mkdir, writeFile, readFile, readdir, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { mock } from "node:test";
import { syncBuiltinESMExports } from "node:module";
import { z } from "zod";
import { agentMethods } from "../../../../../src/broker/server/agent-methods.js";
import { jobMethods } from "../../../../../src/broker/server/job-methods.js";
import { fleetMethods } from "../../../../../src/broker/server/fleet-methods.js";
import { strigoiMethods } from "../../../../../src/broker/server/strigoi-methods.js";
import { FleetProjectService } from "../../../../../src/broker/fleet-project-service.js";
import { FleetPreferenceStore } from "../../../../../src/persistence/fleet-preference-store.js";
import { WorkerPreferenceStore } from "../../../../../src/persistence/worker-preference-store.js";
import { WorkflowService } from "../../../../../src/orchestration/workflow-service.js";
import { WorkflowStore } from "../../../../../src/persistence/workflow-store.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { WorkflowRunSchema } from "../../../../../src/domain/workflow.js";
import { JobStore } from "../../../../../src/persistence/job-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { AdmissionScheduler } from "../../../../../src/control-plane/admission-scheduler.js";
import { BudgetLedger } from "../../../../../src/control-plane/budget-ledger.js";
import { JobControlPlane } from "../../../../../src/control-plane/job-control-plane.js";
import { BrokerRuntimeConfigSchema } from "../../../../../src/config.js";
import { defaultProviderRegistry } from "../../../../../src/control-plane/provider-registry.js";
import { InstructionQueue } from "../../../../../src/orchestration/instruction-queue.js";
import { InstructionStore } from "../../../../../src/persistence/instruction-store.js";
import { StrigoiDelivery } from "../../../../../src/orchestration/strigoi-delivery.js";
import { StrigoiAdmission } from "../../../../../src/orchestration/strigoi-admission.js";
import { composeStrigoiEvidence } from "../../../../../src/persistence/strigoi-evidence-runtime.js";
import { StrigoiContinuity } from "../../../../../src/orchestration/strigoi-continuity.js";
import { StrigoiSuccession } from "../../../../../src/orchestration/strigoi-succession.js";
import { StrigoiTurns } from "../../../../../src/orchestration/strigoi-turns.js";
import { StrigoiWorkerRecovery } from "../../../../../src/orchestration/strigoi-worker-recovery.js";
import { StrigoiLifecycle } from "../../../../../src/orchestration/strigoi-lifecycle.js";
import { StrigoiControl } from "../../../../../src/orchestration/strigoi-control.js";
import { StrigoiLegacyRetirement } from "../../../../../src/orchestration/strigoi-legacy-retirement.js";
import { SessionRecordSchema } from "../../../../../src/domain/session.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import type { StrigoiState } from "../../../../../src/domain/strigoi.js";

const at = "2026-12-15T00:00:00.123Z";
const id = (n: number) => "10000000-0000-4000-8000-" + String(n).padStart(12, "0");
const actor = id(1), other = id(2);
let serial = 100;
const sources = { now: () => at, idFactory: () => id(serial++) };
const methods = { ...agentMethods, ...jobMethods, ...fleetMethods, ...strigoiMethods };
async function tree(root: string) {
  const files = [];
  for (const path of (await readdir(root, { recursive: true })).sort()) {
    // SQLite lock state belongs to the coordination implementation.
    if (path.endsWith(".lock.sqlite")) continue;
    const info = await stat(join(root, path));
    files.push({ path, mode: info.mode & 0o7777, ...(info.isFile() ? { body: await readFile(join(root, path), "utf8") } : {}) });
  }
  return files;
}
type Run = (method: string, params: object) => Promise<unknown>;
async function fixture(name: string, setup: (root: string) => Promise<object>, exercise: (run: Run) => Promise<void>) {
  const root = await mkdtemp(join(tmpdir(), "rt-jobs-"));
  const calls: unknown[] = [];
  serial = 10;
  try {
    const options = await setup(root);
    const before = await tree(root);
    serial = 100;
    await exercise(async (method, params) => {
      try {
        const result = await methods[method]!({ options } as never, {} as never, { type: "request", id: 1, method, params });
        calls.push({ method, params, result });
        return result;
      } catch (e) {
        const code = e instanceof z.ZodError ? "INVALID_REQUEST" : (e as NodeJS.ErrnoException).code;
        if (!code) throw e;
        calls.push({ method, params, error: { code, message: (e as Error).message } });
      }
    });
    const after = await tree(root);
    const lines = ["{", '"before":' + JSON.stringify(before) + ',', '"calls":[',
      calls.map(c => JSON.stringify(c)).join(",\n"), '],', '"after":' + JSON.stringify(after), '}', ''];
    await writeFile(new URL(name + ".json", import.meta.url), lines.join("\n").replaceAll(root, "$STATE"));
  } finally { await rm(root, { recursive: true, force: true }); }
}
mock.timers.enable({ apis: ["Date"], now: Date.parse(at) });
mock.method(crypto, "randomUUID", sources.idFactory);
syncBuiltinESMExports();

await fixture("jobs", async root => {
  const workerPreferences = new WorkerPreferenceStore(root);
  await workerPreferences.set({ caveman: true });
  const config = BrokerRuntimeConfigSchema.parse({});
  const scheduler = new AdmissionScheduler({ limits: config.concurrency, ...sources });
  const budgets = new BudgetLedger({ declaration: config.budget, now: sources.now });
  const controlPlane = new JobControlPlane({ registry: defaultProviderRegistry(), journal: new Journal(root),
    store: new JobStore(root, sources), scheduler, budgets, ...sources });
  controlPlane.registerAdapter({ provider: "codex",
    dispatch: async ({ jobId }) => ({ schemaVersion: 1, jobId, acceptedAt: at }),
    cancel: async ({ jobId }) => ({ accepted: true, jobId }), onReport: () => () => {} });
  await controlPlane.recover();
  scheduler.openAdmission();
  return { controlPlane, workerPreferences };
}, async run => {
  const request = { provider: "codex", cwd: "/work", sandbox: "read-only", instruction: "observe" };
  const submit = { request, correlationId: id(3), idempotencyKey: "test" };
  await run("job.submit", submit);
  await run("job.submit", submit);
  const intent = { schemaVersion: 1, delegationId: id(4), correlationId: id(5), parentJobId: id(100), request };
  await run("job.delegate", intent);
  await run("job.delegate", { ...intent, delegationId: id(6), parentJobId: id(99) });
  await run("job.cancel", { jobId: id(100), reason: "stop" });
  await run("job.cancel", { jobId: id(106) });
  await run("job.cancel", { jobId: id(91) });
  await run("job.submit", { ...submit, idempotencyKey: "unknown", request: { ...request, provider: "unknown" } });
  await run("job.submit", { request: { ...request, cwd: "relative" } });
  await run("job.submit", { ...submit, idempotencyKey: "container", request: { ...request, executor: "orbstack-container" } });
  await run("job.submit", { ...submit, idempotencyKey: "missing", request: { ...request, provider: "claude" } });
});
await fixture("workflow", async root => {
  const store = new WorkflowStore(root);
  await store.putRun(WorkflowRunSchema.parse({ id: id(9), ownerSessionId: actor, name: "test",
    participantSessionIds: [actor, other], limits: { maxHops: 1, maxMessages: 4, maxTurns: 1 },
    status: "active", messageCount: 0, turnCount: 0, createdAt: at, updatedAt: at }));
  const bindings = new OrchestratorStore(root);
  const registry = { get: () => { throw Error("unexpected lookup"); } };
  const instructions = new InstructionQueue(registry as never, bindings, new InstructionStore(root));
  return { workflows: new WorkflowService(registry, bindings, store, instructions), instructions };
}, async run => {
  const send = (p: object) => run("agent.workflow.send", { actorSessionId: actor,
    targetSessionId: other, runId: id(9), text: " \ufeff hi 🦀 ", ...p });
  await send({ messageId: id(40) });
  await send({ messageId: id(40), text: "duplicate" });
  await send({ causationId: id(40), messageId: id(41) });
  await send({ causationId: id(41) });
  await send({ causationId: id(42) });
  await send({ wake: true, messageId: id(42) });
  await send({ wake: true, messageId: id(42) });
  await send({ wake: true });
  await send({});
  await send({});
  await send({ actorSessionId: id(99) });
  await send({ targetSessionId: id(99) });
  await send({ runId: id(99) });
  await send({ text: "  " });
  await run("agent.instruction.flush", { sessionId: actor });
  await run("agent.instruction.flush", { sessionId: "no" });
});
await fixture("wake", async root => {
  const store = new WorkflowStore(root);
  await store.putRun(WorkflowRunSchema.parse({ id: id(9), ownerSessionId: actor, name: "wake",
    participantSessionIds: [actor, other], limits: {}, status: "active", messageCount: 0,
    turnCount: 0, createdAt: at, updatedAt: at }));
  const bindings = new OrchestratorStore(root);
  const scope = { kind: "workspace" as const, cwd: "/work" };
  await bindings.put({ key: "workspace:/work", kind: "primary", sessionId: actor, provider: "codex", cwd: "/work",
    sandbox: "read-only", scope, grant: { subjectSessionId: actor, capabilities: ["workflow.run","thread.enqueue"], scope },
    createdAt: at, updatedAt: at });
  // As in the close-track routing fixture, keep the catalog terminal. The
  // injected composer exclusively owns live outcomes, with no recovered PID.
  const get = (sessionId: string) => SessionRecordSchema.parse({ id: sessionId, provider: "codex", cwd: "/work",
    detached: true, sandbox: "read-only", createdAt: at, updatedAt: at, executionState: "exited",
    attachmentState: "detached", pid: 0, exitCode: 0, childIds: [] });
  await mkdir(join(root,"sessions"),{mode:0o700});
  await writeFile(join(root,"sessions/catalog.jsonl"), [actor,other].map((sessionId,i) => JSON.stringify({
    recordType:"session.snapshot",record:get(sessionId),eventId:id(75+i),persistedAt:at })+"\n").join(""),{mode:0o600});
  let attempts = 0;
  const registry = { get, submitInstruction: async () => ++attempts === 1
    ? { state: "queued", hold: "observation-changed", at } : { state: "rendered", at, expectedTurn: 1 } };
  const instructions = new InstructionQueue(registry as never, bindings, new InstructionStore(root));
  return { workflows: new WorkflowService(registry, bindings, store, instructions), instructions };
}, async run => {
  const request = { actorSessionId: actor, runId: id(9), targetSessionId: other, messageId: id(20), text: "hello", wake: true };
  await run("agent.workflow.send", request);
  await run("agent.workflow.send", request);
  await run("agent.instruction.flush", { sessionId: other });
  await run("agent.instruction.flush", { sessionId: other });
});
await fixture("fleet", async root => ({
  fleetProjects: new FleetProjectService({ store: new FleetPreferenceStore(root), gitIn: cwd => async args => {
    if (cwd === "/bad") throw Error("unknown path");
    if (args[1] === "--show-toplevel") return cwd + "\n";
    return cwd === "/linked" && args[1] === "--git-dir" ? "/repo/.git/worktrees/linked" : "/repo/.git";
  } }),
}), async run => {
  const add = "fleet.project.add", remove = "fleet.project.remove";
  await run(add, { path: "relative" });
  await run(add, { path: "/bad" });
  await run(add, { path: "/linked" });
  await run(add, { path: "/linked", acceptParent: true });
  await run(add, { path: "/repo" });
  await run(remove, { path: "/linked" });
  await run(remove, { path: "/bad" });
  await run(add, { path: "/repo" });
  await run(remove, { path: "/repo" });
});
const selection = { provider: "codex", model: "gpt-5.6-sol", cwd: "/work", mutationId: "configure" };
async function resident(root: string, active = false) {
  const evidence = composeStrigoiEvidence(root);
  const bindings = evidence.orchestratorStore, repository = bindings.strigoi;
  evidence.sources.attach(new ThreadTranscriptStore(root), () => new SessionStore(root).load());
  const { before } = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8"));
  const session = SessionRecordSchema.parse({ ...JSON.parse(before["sessions/catalog.jsonl"].body).record,
    executor: "host", pid: 12345, exitCode: -1, codexActorMarker: true,
    launchRecord: { mode: "launch", transport: "pty", resolvedAt: at, executable: "node", cwd: "/work",
      args: ["/work/providers/codex/remote-mcp-launch.js","--actor-session",actor,"--remote","unix://"],
      cyberdeckEnv: {}, inheritedEnvCount: 0, truncated: false } });
  if (active) {
    const initial: StrigoiState = JSON.parse(before["orchestration/strigoi/records.jsonl"].body).state;
    initial.transition = { id: id(21), expectedIncarnation: 0, reason: "test", phase: "committed",
      attempts: 1, requestedAt: at, successor: { sessionId: actor, incarnation: 1, generation: 3 } };
    await repository.compareAndSwap(0, "initial", initial);
    await repository.compareAndSwap(1, "suspend", { ...initial, desired: "suspended", revision: 2 });
    await mkdir(join(root, "sessions"), { mode: 0o700 });
    await writeFile(join(root, "sessions/catalog.jsonl"), JSON.stringify({ schemaVersion: 1,
      recordType: "session.snapshot", eventId: id(22), persistedAt: at, record: session }) + "\n", { mode: 0o600 });
  }
  const registry = { get: () => session, ownsProcess: () => false } as never;
  const admission = new StrigoiAdmission(repository, bindings, registry);
  const options = { repository, bindings, admission, registry, verifyContinuity: evidence.verify, manager: {} as never };
  const lifecycle = new StrigoiLifecycle(options);
  lifecycle.wakeSuccession = () => {};
  const legacyRetirement = new StrigoiLegacyRetirement({ ...options, probe: async () => ({ observedAt: at,
    homeDirectory: "/managed", socketPath: "/fake", daemonIdentitySha256: "f".repeat(64), daemonPid: 20,
    kind: "host-group-absent-and-managed-daemon-empty" }) });
  const instructions = new InstructionQueue(registry, bindings, evidence.instructionStore, undefined, admission);
  const delivery = new StrigoiDelivery({ ...options, instructions, authorizeWorker: async () => { throw Error("unexpected worker"); },
    workflows: { continuationHolds: async () => [] }, demand: async () => false });
  const strigoi = new StrigoiControl({ ...options, lifecycle, legacyRetirement, delivery,
    succession: {} as never, continuity: {} as never, validateSelection: async () => {} });
  return { strigoi, instructions };
}
const submit = { message: " \ufeff check 🦀 ", messageId: id(18) };
await fixture("configure", resident, async run => {
  await run("strigoi.submit", submit);
  await run("strigoi.configure", { ...selection, cwd: "relative" });
  await run("strigoi.configure", selection);
  await run("strigoi.configure", selection);
  await run("strigoi.suspend", { mutationId: "suspend" });
  await run("strigoi.configure", selection);
  await run("strigoi.legacyRetirementInspect", {});
  await run("strigoi.legacyRetirementConfirm", {});
});
await fixture("resident", root => resident(root, true), async run => {
  await run("strigoi.submit", submit);
  await run("strigoi.submit", submit);
  await run("strigoi.submit", { ...submit, message: "conflict" });
  await run("strigoi.submit", { message: " " });
  // A running Strigoi never moves to another cwd.
  await run("strigoi.configure", { ...selection, cwd: "/elsewhere" });
  const inspect = await run("strigoi.legacyRetirementInspect", {}) as { recordSha256: string };
  const request = { sessionId: actor, generation: 3, pid: 12345, transitionId: id(21), expectedRevision: 2,
    recordSha256: inspect.recordSha256, mutationId: "legacy", confirmHostPtyProvenance: true,
    provenance: "  simulated provenance for offline fixture  ", managedHome: "/managed", confirmManagedDaemonProvenance: true };
  const confirm = "strigoi.legacyRetirementConfirm";
  await run(confirm, { ...request, pid: 88 });
  await run(confirm, { ...request, managedHome: "/other" });
  await run(confirm, request);
  await run(confirm, request);
  await run(confirm, { ...request, provenance: "changed provenance for replay" });
});
// A running Strigoi takes a new model and effort for its next renewal; the binding stays put.
await fixture("reconfigure", root => resident(root, true), async run => {
  await run("strigoi.configure", { ...selection, cwd: "/elsewhere" });
  await run("strigoi.configure", { ...selection, effort: "persistent" });
  await run("strigoi.configure", { ...selection, effort: "persistent", mutationId: "again" });
  await run("strigoi.inspect", {});
});
mock.reset();
syncBuiltinESMExports();

// Exercise the reserved start callback chain without a session process. The
// registry holds only synthetic ownership evidence, never PID-derived liveness.
for (const mode of ["owned","modal","unresolved","failed","renew","changed"]) {
  const renewal = mode === "renew" || mode === "changed";
  const root = await mkdtemp(join(tmpdir(), "rt-jobs-start-"));
  serial = 100;
  mock.timers.enable({ apis: ["Date"], now: Date.parse(at) });
  const original = crypto.randomUUID;
  // Keep the scratch IDs for temporary files and coordination locks out of
  // the renewal sequence. Only persisted IDs consume the injected clock.
  if (renewal) crypto.randomUUID = function () {
    const frame = new Error().stack?.split("\n")[2] ?? "";
    return (/strigoi-(?:packets|succession)\.ts/.test(frame)
      || /artifact-store\.ts/.test(frame) && !frame.includes("atomicWrite"))
      ? sources.idFactory() as ReturnType<typeof original> : original();
  };
  else mock.method(crypto, "randomUUID", sources.idFactory);
  syncBuiltinESMExports();
  try {
    const evidence = composeStrigoiEvidence(root);
    const bindings = evidence.orchestratorStore;
    const repository = bindings.strigoi;
    let session: Record<string, unknown> | undefined;
    let starts = 0, checks = 0, prompt = "";
    const registry = {
      get: (sessionId: string) => renewal && sessionId === actor ? {id:actor,generation:3,exitCode:0}
        : session?.id === sessionId ? session : undefined,
      ownsProcess: (sessionId: string) => (renewal || mode === "owned" || mode === "modal") && session?.id === sessionId,
      residentRetirement: async (sessionId: string, generation: number) =>
        renewal && sessionId === actor && generation === 3 ? "confirmed" : "unknown",
      workerTruth: () => ({ modalOpen: mode === "modal" }),
      launchOutcome: () => mode === "failed" ? { kind: "failed", error: Object.assign(Error("bad selection"), { code: "INVALID_SELECTION" }) }
        : mode === "unresolved" || mode === "changed" && ++checks > 1 ? { kind: "unresolved" } : { kind: "owned", session },
      start: async (req: {providerInstructions: string}, _: unknown, record: (r: unknown) => Promise<void>, _id: unknown,
        activate: (apply: () => void) => Promise<void>, reservation: {sessionId: string}) => {
        if (++starts > 1) throw Error("duplicate start");
        prompt = req.providerInstructions;
        const row = { id: reservation.sessionId, provider: "codex", cwd: "/work", sandbox: "read-only", generation: 7,
          executionState: "active", exitCode: null };
        await record(row);
        await activate(() => { session = row; });
      },
    } as never;
    const admission = new StrigoiAdmission(repository, bindings, registry);
    const options = { bindings, repository, registry, admission,
      alfredSkillPath: join(root,"absent.md"), manager: { prepareResident: async () => ({request:{providerInstructions:"system"}}),
        observeResident: async () => {} } as never, packets:evidence.packets, sources:evidence.sources };
    const lifecycle = new StrigoiLifecycle(options);
    lifecycle.wakeSuccession = () => {};
    if (renewal) {
      const seed = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8")).before;
      const prior: StrigoiState = JSON.parse(seed["orchestration/strigoi/records.jsonl"].body).state;
      await repository.compareAndSwap(0, "initial", prior);
      new StrigoiSuccession({ ...options, lifecycle, continuity:new StrigoiContinuity(options),
        turns:{} as never, delivery:{hold:async()=>{}, needsAdoption:async()=>false} as never });
    } else await lifecycle.configure({ provider:"codex", model:selection.model, cwd:"/work" }, "initial");
    const before = await tree(root);
    serial = 100;
    await lifecycle.reconcile();
    if (mode !== "changed") await lifecycle.reconcile();
    const after = await tree(root);
    if (starts !== 1) throw Error(JSON.stringify(await lifecycle.inspect()));
    const state = await repository.read();
    if (mode === "renew" && !state.transition?.adoptionDeferred ||
        mode === "changed" && state.hold?.detail !== "Execution changed before activation.") throw Error(JSON.stringify(state));
    const result = JSON.stringify({before,after,prompt,inspection:await lifecycle.inspect()}).replaceAll(root,"$STATE");
    await writeFile(new URL("launch-" + mode + ".json",import.meta.url), result + "\n");
  } finally { mock.reset(); crypto.randomUUID = original; syncBuiltinESMExports(); await rm(root,{recursive:true,force:true}); }
}

// A broker restart after cutover and before a native receipt is acknowledged.
// Replay the provider's recorded semantic turn. No composer operation is legal.
mock.timers.enable({ apis:["Date"], now:Date.parse(at) });
mock.method(crypto,"randomUUID",sources.idFactory);
syncBuiltinESMExports();
serial = 200;
const root = await mkdtemp(join(tmpdir(),"rt-jobs-adoption-"));
try {
  const evidence = composeStrigoiEvidence(root);
  const { orchestratorStore:bindings, packets, sources:inventory, instructionStore } = evidence;
  const repository = bindings.strigoi;
  const seed = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8")).before;
  const prior: StrigoiState = JSON.parse(seed["orchestration/strigoi/records.jsonl"].body).state;
  await repository.compareAndSwap(0,"initial",prior);
  const predecessor = { sessionId:actor, incarnation:1, generation:3 };
  const successor = { sessionId:other, incarnation:2, generation:7 };
  const packet = await packets.write(predecessor,"handoff",[],at);
  const old = prior.activeBinding!;
  const committed: StrigoiState = { ...prior, revision:2, incarnation:2, activeGeneration:7, retainedSessionIds:[actor,other],
    activeBinding:{ ...old, sessionId:other, grant:{...old.grant,subjectSessionId:other},resident:{name:"strigoi",incarnation:2} },
    latestPacket:packet, transition:{ id:id(8), phase:"committed", expectedIncarnation:1, predecessor, successor, packet,
      attempts:1, reason:"operator-request", retirementConfirmedAt:at } };
  await repository.compareAndSwap(1,"committed",committed);
  const attempt = { id:id(66), attempt:1, startedAt:at, outcome:"unknown" as const };
  await repository.compareAndSwap(2,"adopting",{...committed,revision:3,
    transition:{...committed.transition!,phase:"adopting",adoptionTurn:attempt,lastMutationId:"adopting"}});
  const session = SessionRecordSchema.parse({...JSON.parse(seed["sessions/catalog.jsonl"].body).record,
    id:other, generation:7, executionState:"active", exitCode:null });
  await mkdir(join(root,"sessions"),{mode:0o700});
  await writeFile(join(root,"sessions/catalog.jsonl"),JSON.stringify({recordType:"session.snapshot",record:session,eventId:id(16),persistedAt:at})+"\n",{mode:0o600});
  const reply={identity:successor,packetHash:packet.sha256,coverageId:packet.coverageId,handledSourceIds:[],account:"Understood."};
  const event=(n:number,kind:string,text:string,data:object,source="broker")=>JSON.stringify({
    id:id(50+n),cursor:n,sessionId:other,occurredAt:at,kind,source,text,data})+"\n";
  const intent={instructionId:attempt.id,generation:7,successionKind:"adoption"};
  await mkdir(join(root,"threads"),{mode:0o700});
  await writeFile(join(root,"threads/semantic-transcript.jsonl"),[
    event(1,"instruction","adopt",{...intent,instructionState:"queued"}),
    event(2,"instruction","",{...intent,instructionState:"rendered",expectedTurn:1}),
    event(3,"turn",JSON.stringify(reply),{turnNumber:1,transport:"provider-native"},"provider")
  ].join(""),{mode:0o600});
  const transcripts = new ThreadTranscriptStore(root);
  await transcripts.init();
  const registry = {get:()=>session,ownsProcess:()=>true,workerTruth:()=>({modalOpen:false})} as never;
  const admission=new StrigoiAdmission(repository,bindings,registry);
  const options={bindings,repository,registry,admission,manager:{observeResident:async()=>{}} as never,packets,sources:inventory};
  const lifecycle=new StrigoiLifecycle(options);
  lifecycle.wakeSuccession=()=>{};
  const turns=new StrigoiTurns(registry,{read:transcripts.read.bind(transcripts)} as never,evidence.turnPrompt,evidence.turnEvents,evidence.resolveRecoverySourceMap);
  const continuity=new StrigoiContinuity(options);
  const instructions=new InstructionQueue(registry,bindings,instructionStore,undefined,admission);
  const delivery=new StrigoiDelivery({...options,instructions,authorizeWorker:async()=>{throw Error("unexpected worker");},
    workflows:{continuationHolds:async()=>[]},demand:async()=>false});
  const order:string[]=[];
  const workers=new StrigoiWorkerRecovery({...options,
    workers:{recoverResident:async()=>{order.push("workers");return [];}} as never,
    attention:{resumeForSuccessor:async()=>{order.push("attention");}} as never});
  const succession=new StrigoiSuccession({...options,lifecycle,continuity,turns,delivery,workers});
  const before=await tree(root);
  const inspection=await succession.advance(id(8));
  if (inspection.readiness!=="ready"||order.join()!=="workers,attention") throw Error(JSON.stringify(inspection));
  const result=JSON.stringify({before,after:await tree(root),inspection}).replaceAll(root,"$STATE");
  await writeFile(new URL("adopt.json",import.meta.url),result+"\n");
} finally {mock.reset();syncBuiltinESMExports();await rm(root,{recursive:true,force:true});}

// A composer can accept the write and lose its semantic receipt. Re-observe
// the attempt on a second tick without authorizing another keystroke.
{
  // The prompt contains the absolute path and is hashed into later evidence.
  // Exclusive creation fails on collision before the cleanup block can run.
  const root = "/tmp/rt-jobs-checkpoint-73a5bd42";
  await mkdir(root, {mode:0o700});
  const original = crypto.randomUUID;
  mock.timers.enable({ apis:["Date"], now:Date.parse(at) });
  crypto.randomUUID = function () {
    const frame = new Error().stack?.split("\n")[2] ?? "";
    return (/strigoi-(?:packets|succession|store|evidence-runtime)\.ts/.test(frame)
      || /artifact-store\.ts/.test(frame) && !frame.includes("atomicWrite"))
      ? sources.idFactory() as ReturnType<typeof original> : original();
  };
  syncBuiltinESMExports();
  try {
    const evidence = composeStrigoiEvidence(root);
    const { orchestratorStore:bindings, packets, sources:inventory } = evidence;
    const repository = bindings.strigoi;
    const seed = JSON.parse(await readFile(new URL("../p2-strigoi/agent.json", import.meta.url), "utf8")).before;
    const prior: StrigoiState = JSON.parse(seed["orchestration/strigoi/records.jsonl"].body).state;
    await repository.compareAndSwap(0, "initial", prior);
    const row = JSON.parse(seed["sessions/catalog.jsonl"].body);
    const session = SessionRecordSchema.parse({...row.record, executionState:"active", exitCode:null});
    await mkdir(join(root,"sessions"),{mode:0o700});
    await writeFile(join(root,"sessions/catalog.jsonl"),JSON.stringify({...row,record:session})+"\n",{mode:0o600});
    const transcripts = new ThreadTranscriptStore(root,{continuity:evidence.transcriptContinuity,...sources});
    await transcripts.init();
    inventory.attach(transcripts, () => new SessionStore(root).load());
    let submissions = 0, prompt = "";
    const registry = {
      get: () => session, ownsProcess: () => true, residentRetirement: async () => "unknown",
      workerTruth: () => ({modalOpen:false,state:"idle"}),
      submitInstruction: async (_:string,message:string,_source:string,_data:object,_id:string,
        admit:(apply:()=>Promise<void>)=>Promise<void>) => {
        await admit(async()=>{ submissions++; prompt=message; });
        return {state:"rendered", at, expectedTurn:1};
      }
    } as never;
    const admission = new StrigoiAdmission(repository,bindings,registry);
    const options = {bindings,repository,registry,admission,manager:{} as never,packets,sources:inventory};
    const lifecycle = new StrigoiLifecycle(options);
    lifecycle.wakeSuccession = () => {};
    const turns = new StrigoiTurns(registry,transcripts,evidence.turnPrompt,evidence.turnEvents,evidence.resolveRecoverySourceMap);
    const driver = new StrigoiSuccession({...options,lifecycle,continuity:new StrigoiContinuity(options),
      turns,delivery:{hold:async()=>{}} as never});
    const before = await tree(root);
    serial = 100;
    const transition = await driver.renew(1,"operator-request","renew");
    await driver.advance(transition.id);
    const inspection = await driver.advance(transition.id);
    if (submissions !== 1 || inspection.state.transition?.checkpointTurn?.outcome !== "unknown")
      throw Error(JSON.stringify(inspection));
    const result = JSON.stringify({before,after:await tree(root),transition,inspection,prompt}).replaceAll(root,"$STATE");
    await writeFile(new URL("checkpoint.json",import.meta.url),result+"\n");
  } finally { mock.reset(); crypto.randomUUID=original; syncBuiltinESMExports(); await rm(root,{recursive:true,force:true}); }
}
