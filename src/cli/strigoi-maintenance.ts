import { z } from "zod";
import { RpcError } from "../client/rpc-client.js";

export interface MaintenanceRequest {
  residentRequest?: import("./strigoi-maintenance-resident.js").ResidentRequest;
  requestId: string;
  action: "rebuild-and-restart" | "abort" | "status";
  /** The operator accepts that every session except the resident ends with the old broker. */
  stopOtherSessions?: boolean;
}

export interface MaintenanceReport {
  requestId: string;
  outcome: "completed" | "held" | "aborted" | "rolled-back" | "detached";
  reason?: string;
  previousBrokerPid?: number;
  brokerPid?: number;
  sessionId?: string;
  incarnation?: number;
  generation?: number;
  supervisorPid?: number;
}

const pid = z.int().min(2).max(0x7fff_ffff);
const identity = z.object({ sessionId: z.uuid(), incarnation: z.int().positive(), generation: z.int().positive() });
const image = z.strictObject({ inode: z.string().regex(/^\d+:\d+$/), digest: z.hash("sha256") });
export type BrokerImage = z.infer<typeof image>;
export const terminalStep = z.enum(["completed", "aborted", "rolled-back", "held"]);
export const MaintenanceJournal = z.strictObject({
  version: z.literal(1),
  requestId: z.uuid(),
  scope: z.hash("sha256"),
  residentRequestDigest: z.hash("sha256").optional(),
  stopOtherSessions: z.literal(true).optional(),
  previousBrokerPid: pid,
  previousStamp: z.string().min(1).max(512),
  original: image,
  backup: image,
  resident: identity.extend({ providerPid: pid, readiness: z.enum(["passive", "ready"]) }),
  supervisor: z.strictObject({ pid, stamp: z.string().min(1).max(512) }).optional(),
  staged: image.optional(),
  childPid: pid.optional(),
  childStamp: z.string().min(1).max(512).optional(),
  rollback: z.boolean(),
  step: z.enum(["preparing", "detached", "built", "stopping", "draining", "stopped",
    "launching", "launched", "adopting", "aborting", ...terminalStep.options]),
}).refine(record => {
  const { step, previousBrokerPid, resident, original, backup, supervisor, staged, childPid } = record;
  return original.digest === backup.digest && original.inode !== backup.inode
    && (step === "preparing" || step === "held" || supervisor !== undefined)
    && (!staged || (staged.inode !== original.inode && staged.inode !== backup.inode))
    && (staged || ["preparing", "detached", "aborting", "aborted", "held"].includes(step))
    && (childPid || !["launched", "adopting", "completed", "rolled-back"].includes(step))
    && (!childPid || ![previousBrokerPid, resident.providerPid, supervisor?.pid].includes(childPid));
});
export type Journal = z.infer<typeof MaintenanceJournal>;
export type BrokerChannel = {
  request(method: string, params: unknown, options: { timeoutMs: number }): Promise<unknown>;
  close(): void;
};

/** The CLI holds the installation lock and operator proof for this entire protocol. */
export interface MaintenanceHost {
  proveResidentLineage?(providerPid: number): void;
  scope: string;
  load(): Journal | undefined;
  save(record: Journal): void;
  connect(): Promise<BrokerChannel>;
  current(): BrokerImage;
  preflight(original: BrokerImage): BrokerImage;
  build(record: Journal): Promise<BrokerImage>;
  verifyStaging(record: Journal): void;
  /** Check owner, start identity and liveness. For a broker also match the actual executable inode. */
  processStamp(pid: number, image?: BrokerImage): string;
  waitStopped(pid: number): Promise<void>;
  requireVacant(pid: number): void;
  install(record: Journal, target: BrokerImage): void;
  /** Undefined only on definite spawn failure or observed exit without a listener. */
  launch(target: BrokerImage, onSpawn: (pid: number) => void): Promise<BrokerChannel | undefined>;
}

export class MaintenanceHold extends Error {}
export function requireProof(condition: unknown, reason: string): asserts condition {
  if (!condition) throw new MaintenanceHold(reason);
}

export function held(requestId: string, error: unknown): MaintenanceReport {
  // RPC errors, log tails, child output and raw state can carry private data.
  return { requestId, outcome: "held", reason: error instanceof MaintenanceHold ? error.message : "Operation unverified. Check --status with the same request ID." };
}

const broker = z.object({ healthy: z.literal(true), pid, workers: z.object({ activeWorkers: z.int().nonnegative() }) });
const resident = z.object({
  ownership: z.literal("owned"), readiness: z.enum(["passive", "ready"]),
  state: z.object({
    desired: z.literal("enabled"), incarnation: z.int().positive(), activeGeneration: z.int().positive(),
    activeBinding: z.object({ sessionId: z.uuid() }),
  }),
  runtime: z.object({ id: z.uuid(), generation: z.int().positive(), pid, executionState: z.literal("active"), exitCode: z.null() }),
});
const sessions = z.array(z.object({
  id: z.uuid(), generation: z.int().positive().optional(), pid: z.int().nonnegative(),
  executionState: z.enum(["starting", "active", "errored", "exited", "failed", "cancelled"]),
  exitCode: z.int().nullable(),
}));
const proof = identity.extend({
  requestId: z.uuid(), phase: z.enum(["detached", "attached", "aborted"]),
  supervisorPid: pid, brokerPid: pid, ready: z.boolean(),
});
type Proof = z.infer<typeof proof>;
const refusal = z.object({ requestId: z.uuid(), brokerPid: pid, phase: z.literal("held"), ready: z.literal(false) });
class PreparationRefused extends MaintenanceHold {}

async function rpc<T>(client: BrokerChannel, method: string, schema: z.ZodType<T>, params: unknown = {}): Promise<T> {
  const result = schema.safeParse(await client.request(method, params, { timeoutMs: 15_000 }));
  requireProof(result.success, `Missing or invalid ${method} proof`);
  return result.data;
}

async function inspect(client: BrokerChannel): Promise<Journal["resident"]> {
  const { state, runtime, readiness } = await rpc(client, "strigoi.inspect", resident);
  requireProof(state.activeBinding.sessionId === runtime.id && state.activeGeneration === runtime.generation,
    "Resident binding and runtime disagree");
  return { sessionId: runtime.id, incarnation: state.incarnation, generation: runtime.generation, providerPid: runtime.pid, readiness };
}

function sameResident(a: Journal["resident"], b: z.infer<typeof identity>): boolean {
  return a.sessionId === b.sessionId && a.incarnation === b.incarnation && a.generation === b.generation;
}

async function checkImpact(client: BrokerChannel, record: Pick<Journal, "resident" | "previousBrokerPid" | "stopOtherSessions">) {
  const rows = await rpc(client, "session.list", sessions);
  const own = rows.filter(row => row.id === record.resident.sessionId);
  requireProof(own.length === 1 && own[0]?.generation === record.resident.generation && own[0].pid === record.resident.providerPid
    && own[0].executionState === "active" && own[0].exitCode === null, "Resident session evidence missing or changed");
  requireProof(record.stopOtherSessions || rows.every(row => row.id === record.resident.sessionId ||
    (row.executionState !== "active" && row.executionState !== "starting" &&
      (row.executionState !== "errored" || row.exitCode !== null))), "Another session may be live");
  const status = await rpc(client, "broker.status", broker);
  requireProof(status.pid === record.previousBrokerPid
    && (record.stopOtherSessions || status.workers.activeWorkers === 0), "Broker changed or has active workers");
}

async function maintenance(client: BrokerChannel, record: Journal, action: "prepare" | "status" | "abort" | "adopt"): Promise<Proof> {
  const raw = await rpc(client, "strigoi.maintenance", z.unknown(), {
    action, requestId: record.requestId,
    ...(action === "prepare" ? { ...(record.stopOtherSessions && { stopOtherSessions: true }),
      approval: { kind: "operator-request", quote: record.residentRequestDigest
        ? "Strigoi operator request digest " + record.residentRequestDigest
        : "cyberdeck strigoi maintain --confirm-rebuild-and-restart"
          + (record.stopOtherSessions ? " --stop-other-sessions" : "") } } : {}),
  });
  const denied = refusal.safeParse(raw);
  if (record.step === "preparing" && denied.success && denied.data.requestId === record.requestId
    && denied.data.brokerPid === record.previousBrokerPid) throw new PreparationRefused("Broker refused preparation");
  const parsed = proof.safeParse(raw);
  requireProof(parsed.success, "Missing or invalid strigoi.maintenance proof");
  const reply = parsed.data;
  requireProof(reply.requestId === record.requestId && sameResident(record.resident, reply)
    && reply.brokerPid === (record.childPid ?? record.previousBrokerPid)
    && reply.supervisorPid !== record.previousBrokerPid && reply.supervisorPid !== reply.brokerPid
    && reply.supervisorPid !== record.resident.providerPid && reply.supervisorPid !== process.pid
    && (!record.supervisor || record.supervisor.pid === reply.supervisorPid),
  "Maintenance proof does not match this request, resident or broker");
  requireProof(reply.ready || reply.phase === "aborted", "Resident supervisor is not ready");
  return reply;
}

function checkSupervisor(host: MaintenanceHost, record: Journal) {
  const supervisor = record.supervisor;
  requireProof(supervisor && host.processStamp(supervisor.pid) === supervisor.stamp,
    "Independent supervisor liveness or identity lost");
}

function checkOriginal(host: MaintenanceHost, record: Journal) {
  requireProof(host.processStamp(record.previousBrokerPid, record.original) === record.previousStamp,
    "Original broker process changed");
}

function checkReplacement(host: MaintenanceHost, record: Journal, pid: number) {
  const target = record.rollback ? record.backup : record.staged;
  requireProof(target && pid === record.childPid && pid !== record.previousBrokerPid, "Unexpected replacement broker");
  const installed = host.current();
  requireProof(installed.inode === target.inode && installed.digest === target.digest, "Installed broker changed");
  const stamp = host.processStamp(pid, target);
  requireProof(!record.childStamp || record.childStamp === stamp, "Replacement process changed");
  record.childStamp = stamp;
}

function result(record: Journal, outcome: MaintenanceReport["outcome"]): MaintenanceReport {
  const { requestId, previousBrokerPid, resident: { sessionId, incarnation, generation } } = record;
  return { requestId, outcome, previousBrokerPid, brokerPid: record.childPid ?? previousBrokerPid,
    sessionId, incarnation, generation, ...(record.supervisor && { supervisorPid: record.supervisor.pid }),
    ...(outcome === "held" && { reason: "Preparation refused. Original broker retained. Use a new request ID after resolving the refusal." }) };
}

async function confirmAvailability(client: BrokerChannel, record: Journal, expectedPid: number) {
  const after = await inspect(client);
  requireProof(sameResident(record.resident, after) && record.resident.providerPid === after.providerPid
    && (record.resident.readiness === "passive" || after.readiness === "ready"),
  "Original resident availability was not restored");
  const status = await rpc(client, "broker.status", broker);
  requireProof(status.pid === expectedPid, "Broker changed during reattachment");
}

async function finish(host: MaintenanceHost, client: BrokerChannel, record: Journal, reply: Proof, abort: boolean) {
  if (reply.phase === "detached") {
    checkSupervisor(host, record);
    record.step = abort ? "aborting" : "adopting";
    host.save(record);
    const action = abort ? "abort" : "adopt";
    const changed = await maintenance(client, record, action);
    requireProof(changed.phase === (abort ? "aborted" : "attached"), "Reattachment was not confirmed");
    reply = await maintenance(client, record, "status");
  }
  requireProof(reply.phase === (abort ? "aborted" : "attached"), "Unexpected reattachment state");
  await confirmAvailability(client, record, reply.brokerPid);
  if (record.childPid !== undefined) {
    checkReplacement(host, record, reply.brokerPid);
  } else {
    requireProof(abort, "No new broker was proven");
    checkOriginal(host, record);
  }
  checkSupervisor(host, record);
  record.step = record.rollback ? "rolled-back" : abort ? "aborted" : "completed";
  host.save(record);
  return result(record, record.step);
}

/** Persist the intent before each irreversible boundary. Never retry an ambiguous shutdown or spawn. */
export async function maintain(request: MaintenanceRequest, host: MaintenanceHost): Promise<MaintenanceReport> {
  let client: BrokerChannel | undefined;
  let record: Journal | undefined;
  try {
    record = host.load();
    requireProof(!record || (record.scope === host.scope && record.requestId === request.requestId),
      "A different request or installation owns this maintenance record");
    const origin = request.residentRequest;
    const proveCaller = (active: Journal["resident"]) => {
      if (!origin) return;
      requireProof(origin.sessionId === active.sessionId && z.hash("sha256").safeParse(origin.digest).success,
        "Resident request does not match the active binding");
      requireProof(host.proveResidentLineage, "Resident caller verification unavailable");
      host.proveResidentLineage(active.providerPid);
    };
    if (record && origin) {
      requireProof(record.residentRequestDigest === origin.digest, "Operator request changed during maintenance");
      proveCaller(record.resident);
    }
    // A retry can neither widen nor narrow what the recorded request may stop.
    requireProof(!record || request.action !== "rebuild-and-restart"
      || (record.stopOtherSessions ?? false) === (request.stopOtherSessions ?? false),
    "This request was recorded with a different --stop-other-sessions choice");
    const previous = terminalStep.safeParse(record?.step);
    if (record && previous.success) return result(record, previous.data);
    if (!record) {
      requireProof(request.action === "rebuild-and-restart", "No local maintenance record for this request");
      client = await host.connect();
      const { pid: previousBrokerPid } = await rpc(client, "broker.status", broker);
      const original = host.current();
      const previousStamp = host.processStamp(previousBrokerPid, original);
      const before = await inspect(client);
      proveCaller(before);
      await checkImpact(client, { previousBrokerPid, resident: before,
        ...(request.stopOtherSessions && { stopOtherSessions: true }) });
      const backup = host.preflight(original);
      requireProof(backup.digest === original.digest && backup.inode !== original.inode, "Known-good backup missing");
      record = { version: 1, requestId: request.requestId, scope: host.scope, original, backup,
        ...(origin && { residentRequestDigest: origin.digest }),
        ...(request.stopOtherSessions && { stopOtherSessions: true }),
        previousBrokerPid, previousStamp, resident: before, step: "preparing", rollback: false };
      checkOriginal(host, record);
      host.save(record);
      const reply = await maintenance(client, record, "prepare");
      requireProof(reply.phase === "detached", "Prepare did not detach the resident");
      record.supervisor = { pid: reply.supervisorPid, stamp: host.processStamp(reply.supervisorPid) };
      record.step = "detached";
      host.save(record);
    }

    if (request.action === "status") {
      client = await host.connect();
      const status = await rpc(client, "broker.status", broker);
      requireProof(status.pid === (record.childPid ?? record.previousBrokerPid), "Unexpected serving broker");
      if (record.childPid) checkReplacement(host, record, status.pid);
      else checkOriginal(host, record);
      const reply = await maintenance(client, record, "status");
      if (record.supervisor) checkSupervisor(host, record);
      else record.supervisor = { pid: reply.supervisorPid, stamp: host.processStamp(reply.supervisorPid) };
      requireProof(reply.phase === "detached", "Reconcile the unfinished request with its original confirmation");
      return result(record, "detached");
    }

    const abort = request.action === "abort" || record.step === "aborting";
    if (["preparing", "detached", "built", "aborting"].includes(record.step) && !record.childPid) {
      client ??= await host.connect();
      checkOriginal(host, record);
      let reply = await maintenance(client, record, "status");
      if (!record.supervisor) {
        record.supervisor = { pid: reply.supervisorPid, stamp: host.processStamp(reply.supervisorPid) };
        record.step = "detached";
        host.save(record);
      }
      checkSupervisor(host, record);
      if (abort || reply.phase === "aborted") return await finish(host, client, record, reply, true);
      requireProof(reply.phase === "detached", "No verified detach");
      try {
        await checkImpact(client, record);
        if (record.step === "detached") {
          checkOriginal(host, record);
          checkSupervisor(host, record);
          record.staged = await host.build(record);
        }
        host.verifyStaging(record);
        await checkImpact(client, record);
      } catch (error) {
        // Only the unchanged, still-detached original can be unwound here.
        checkOriginal(host, record);
        checkSupervisor(host, record);
        reply = await maintenance(client, record, "status");
        const restored = await finish(host, client, record, reply, true);
        return { ...restored, reason: error instanceof MaintenanceHold ? error.message : "Staging failed. Original broker retained." };
      }
      if (record.step === "detached") {
        record.step = "built";
        host.save(record);
      }
      reply = await maintenance(client, record, "status");
      requireProof(reply.phase === "detached", "Detach no longer valid");
      checkOriginal(host, record);
      checkSupervisor(host, record);
      record.step = "stopping";
      host.save(record);
      try {
        await rpc(client, "broker.shutdown", z.object({ shuttingDown: z.literal(true) }));
      } catch (error) {
        // The native server only shuts down on a successful method response. A lost
        // response, malformed acknowledgement or timeout cannot prove refusal.
        if (!(error instanceof RpcError) || ["BROKER_DISCONNECTED", "CONTROL_PLANE_TIMEOUT"].includes(error.code)) throw error;
        checkOriginal(host, record);
        checkSupervisor(host, record);
        record.step = "aborting";
        host.save(record);
        const detached = await maintenance(client, record, "status");
        const restored = await finish(host, client, record, detached, true);
        return { ...restored, reason: "Shutdown refused. Original broker retained." };
      }
      record.step = "draining";
      host.save(record);
      client.close();
      client = undefined;
    }

    requireProof(record.step !== "stopping", "Shutdown outcome unknown. No restart attempted.");
    if (record.step === "draining") {
      await host.waitStopped(record.previousBrokerPid);
      record.step = "stopped";
      host.save(record);
    }

    // The launcher could have died after recording its child's PID but before seeing
    // the child's exit. Only an explicit abort, before adoption, may restore here.
    if (abort && record.step === "launched" && !record.rollback && record.childPid) {
      try { client = await host.connect(); }
      catch {
        host.requireVacant(record.childPid);
        record.rollback = true;
        record.childPid = undefined;
        record.step = "stopped";
        host.save(record);
      }
    }

    while (record.step === "stopped") {
      checkSupervisor(host, record);
      host.requireVacant(record.previousBrokerPid);
      record.rollback ||= abort;
      const target = record.rollback ? record.backup : record.staged;
      requireProof(target, "Expected replacement executable unavailable");
      host.save(record);
      host.install(record, target);
      checkSupervisor(host, record);
      host.requireVacant(record.previousBrokerPid);
      record.step = "launching";
      host.save(record);
      const launching = record;
      client = await host.launch(target, pid => {
        requireProof(pid !== launching.previousBrokerPid && pid !== launching.supervisor?.pid
          && pid !== launching.resident.providerPid, "Replacement PID reused");
        launching.childPid = pid;
        launching.step = "launched";
        host.save(launching);
      });
      if (client) break;
      requireProof(!record.rollback, "Known-good broker also failed to start");
      host.requireVacant(record.childPid ?? record.previousBrokerPid);
      record.rollback = true;
      record.childPid = undefined;
      record.step = "stopped";
      host.save(record);
    }

    requireProof(record.childPid, "Launch outcome unknown. No additional restart attempted.");
    client ??= await host.connect();
    const status = await rpc(client, "broker.status", broker);
    checkReplacement(host, record, status.pid);
    checkSupervisor(host, record);
    const reply = await maintenance(client, record, "status");
    return await finish(host, client, record, reply, record.rollback || (abort && reply.phase !== "attached"));
  } catch (error) {
    // Archive a definite refusal only after proving the old resident is still
    // available. Keep unknown outcomes pending, including a lost prepare reply.
    if (request.action !== "status" && record?.step === "preparing" && client &&
      (error instanceof PreparationRefused || (error instanceof RpcError
        // The broker validates the whole request before it reserves anything. An older one rejects the unknown flag here.
        && ["METHOD_NOT_FOUND", "INVALID_REQUEST"].includes(error.code)))) {
      try {
        await confirmAvailability(client, record, record.previousBrokerPid);
        checkOriginal(host, record);
        record.step = "held";
        host.save(record);
        return result(record, "held");
      } catch (unconfirmed) { return held(request.requestId, unconfirmed); }
    }
    return held(request.requestId, error);
  } finally { client?.close(); }
}
