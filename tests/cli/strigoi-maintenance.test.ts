import { randomUUID } from "node:crypto";
import { describe, expect, it, vi } from "vitest";
import { createProgram } from "../../src/cli/full-program.js";
import { RpcError } from "../../src/client/rpc-client.js";
import {
  maintain, MaintenanceHold, MaintenanceJournal, type BrokerChannel, type Journal, type MaintenanceHost,
  type MaintenanceRequest,
} from "../../src/cli/strigoi-maintenance.js";

const requestId = randomUUID();
const run = { action: "rebuild-and-restart", requestId } as const;
const oldPid = 210, newPid = 150, rollbackPid = 310;
const resident = { sessionId: randomUUID(), incarnation: 4, generation: 2 };
const row = { id: resident.sessionId, pid: 911, generation: 2, executionState: "active", exitCode: null };
const original = { inode: "1:2", digest: "a".repeat(64) };
const backup = { inode: "1:3", digest: original.digest };
const staged = { inode: "1:4", digest: "b".repeat(64) };

function fixture() {
  const events: string[] = [];
  let record: Journal | undefined;
  let serving = oldPid;
  let installed = original;
  const reply = { ...resident, phase: "attached", ready: true, requestId, supervisorPid: 555 };
  const faults = {
    override: (_action: string, value: unknown): unknown => value,
    afterSave: (_step: Journal["step"]) => {},
    launch: (_rollback: boolean) => true,
    imageMismatch: false,
    deadSupervisor: false,
    unavailable: false,
    refusal: false,
  };
  const connection = (): BrokerChannel => {
    const pid = serving;
    return {
      async request(method, params) {
        const action = method === "strigoi.maintenance" ? (params as { action: string }).action : method;
        events.push(action);
        if (method === "strigoi.maintenance") {
          expect(params).toMatchObject({ requestId });
          if (action === "prepare") {
            expect(params).toMatchObject({ approval: { kind: "operator-request" } });
            reply.phase = "detached";
          } else if (action === "adopt") reply.phase = "attached";
          else if (action === "abort") reply.phase = "aborted";
          return faults.override(action, { ...reply, brokerPid: pid });
        }
        if (method === "broker.status") return faults.override(action, { healthy: true, pid, workers: { activeWorkers: 0 } });
        if (method === "strigoi.inspect") return faults.override(action, {
          ownership: "owned", readiness: "ready", runtime: row,
          state: { desired: "enabled", activeBinding: { sessionId: resident.sessionId }, incarnation: 4, activeGeneration: 2 },
        });
        if (method === "session.list") return faults.override(action, [row]);
        if (method === "broker.shutdown") {
          if (faults.refusal) throw new RpcError("STRIGOI_MAINTENANCE_HELD", "private refusal details");
          serving = 0;
          return faults.override(action, { shuttingDown: true });
        }
        throw new Error("unrecognized method");
      },
      close: () => { events.push("close"); },
    };
  };
  const host: MaintenanceHost = {
    scope: "c".repeat(64),
    load() { return record && structuredClone(record); },
    save(value) {
      record = MaintenanceJournal.parse(value);
      events.push("save:" + value.step);
      faults.afterSave(value.step);
    },
    async connect() {
      if (faults.unavailable || !serving) throw new Error("private connection details");
      return connection();
    },
    current: () => installed,
    preflight() { events.push("backup"); return backup; },
    async build() { events.push("build"); return staged; },
    verifyStaging() { events.push("verify"); },
    processStamp(pid, image) {
      events.push("probe:" + pid);
      if (faults.deadSupervisor && pid === 555) throw new MaintenanceHold("dead supervisor");
      if (image && (faults.imageMismatch || pid !== serving)) throw new MaintenanceHold("image mismatch");
      return `start-${pid}`;
    },
    async waitStopped() { events.push("stop-confirmed"); },
    requireVacant() { if (serving) throw new MaintenanceHold("occupied"); },
    install(_, target) {
      installed = target;
      events.push(target.inode === backup.inode ? "restore" : "install");
    },
    async launch(target, onSpawn) {
      const rollback = target.inode === backup.inode;
      events.push(rollback ? "rollback-launch" : "launch");
      if (!faults.launch(rollback)) return;
      serving = rollback ? rollbackPid : newPid;
      onSpawn(serving);
      return connection();
    },
  };
  return { host, events, faults, reply, loseChild: () => { serving = 0; }, request: (action: MaintenanceRequest["action"] = run.action) =>
    maintain({ requestId, action }, host) };
}

describe("strigoi maintain consent", () => {
  it.each([[], ["--status", "--abort"], ["--abort", "--confirm-rebuild-and-restart"]])("refuses ambiguous consent %j", async (...flags) => {
    const maintainStrigoi = vi.fn();
    const program = createProgram({ maintainStrigoi });
    await expect(program.parseAsync(["strigoi", "maintain", "--request-id", requestId, ...flags], { from: "user" })).rejects.toThrow("exactly one");
    expect(maintainStrigoi).not.toHaveBeenCalled();
  });

  it("rejects filenames or arbitrary command strings as IDs", async () => {
    const maintainStrigoi = vi.fn();
    const program = createProgram({ maintainStrigoi });
    await expect(program.parseAsync(["strigoi", "maintain", "--request-id", "../x; echo unsafe",
      "--confirm-rebuild-and-restart"], { from: "user" })).rejects.toThrow("UUID");
    expect(maintainStrigoi).not.toHaveBeenCalled();
  });

  it.each([["--confirm-rebuild-and-restart", "rebuild-and-restart"], ["--status", "status"], ["--abort", "abort"]])(
    "routes only %s to the dedicated operation", async (flag, action) => {
      const log = vi.spyOn(console, "log").mockImplementation(() => {});
      const maintainStrigoi = vi.fn(async () => ({ requestId, outcome: "completed" as const }));
      const restartBroker = vi.fn();
      try {
        await createProgram({ maintainStrigoi, restartBroker }).parseAsync(
          ["strigoi", "maintain", "--request-id", requestId, flag], { from: "user" });
        expect(maintainStrigoi).toHaveBeenCalledWith({ requestId, action });
        expect(restartBroker).not.toHaveBeenCalled();
      } finally { log.mockRestore(); }
    });
});

describe("operator maintenance transaction", () => {
  it("proves detach and liveness first, then builds, replaces and independently verifies availability", async () => {
    const f = fixture();
    const report = await f.request();
    expect(report).toEqual({ requestId, outcome: "completed", previousBrokerPid: oldPid, brokerPid: newPid,
      ...resident, supervisorPid: 555 });
    expect(f.events.filter(x => !x.startsWith("save:"))).toEqual([
      "broker.status", "probe:210", "strigoi.inspect", "session.list", "broker.status", "backup", "probe:210",
      "prepare", "probe:555", "probe:210", "status", "probe:555", "session.list", "broker.status",
      "probe:210", "probe:555", "build", "verify", "session.list", "broker.status", "status", "probe:210",
      "probe:555", "broker.shutdown", "close", "stop-confirmed", "probe:555", "install", "probe:555", "launch",
      "broker.status", "probe:150", "probe:555", "status", "probe:555", "adopt", "status",
      "strigoi.inspect", "broker.status", "probe:150", "probe:555", "close",
    ]);
    const checkpoint = f.events.length;
    expect(await f.request()).toEqual(report);
    expect(f.events.length).toBe(checkpoint);
  });

  it.each([
    { phase: "attached" }, { phase: "held", reason: "secret" }, { ready: false }, { supervisorPid: oldPid },
    { supervisorPid: row.pid }, { supervisorPid: null }, { requestId: randomUUID() }, { sessionId: randomUUID() },
    { generation: 3 }, { incarnation: 5 }, { brokerPid: 999 },
  ])("holds before build for missing or stale proof %j", async change => {
    const f = fixture();
    f.faults.override = (action, value) => action === "prepare" ? { ...value as object, ...change } : value;
    const report = await f.request();
    expect(report.outcome).toBe("held");
    expect(JSON.stringify(report)).not.toContain("secret");
    expect(f.events).not.toContain("build");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it("does not mistake a broker claim for independent liveness", async () => {
    const f = fixture();
    f.faults.deadSupervisor = true;
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("build");
  });

  it.each(["held", "unsupported", "unknown flag"])("archives a definite %s preparation refusal after proving original availability", async mode => {
    const f = fixture();
    f.faults.override = (action, value) => {
      if (action !== "prepare") return value;
      if (mode === "unsupported") throw new RpcError("METHOD_NOT_FOUND", "no maintenance");
      if (mode === "unknown flag") throw new RpcError("INVALID_REQUEST", "private details");
      return { requestId, phase: "held", brokerPid: oldPid, ready: false, reason: "private details" };
    };
    const report = await f.request();
    expect(report).toMatchObject({ outcome: "held", brokerPid: oldPid });
    expect(JSON.stringify(report)).not.toContain("private details");
    expect(f.host.load()?.step).toBe("held");
    expect(await f.request()).toEqual(report);
    expect(f.events.filter(x => x === "prepare")).toHaveLength(1);
    expect(f.events).not.toContain("build");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it("preserves the pending operation when a refusal cannot be independently confirmed", async () => {
    const f = fixture();
    f.faults.override = (action, value) => {
      if (action === "prepare") return { requestId, phase: "held", brokerPid: oldPid, ready: false };
      if (action === "strigoi.inspect" && f.events.includes("prepare")) return { ...value as object, ownership: "unknown" };
      return value;
    };
    expect((await f.request()).outcome).toBe("held");
    expect(f.host.load()?.step).toBe("preparing");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it.each(["active", "starting", "errored", "invalid"])("blocks unrelated %s records before detaching", async state => {
    const f = fixture();
    f.faults.override = (action, value) => action === "session.list"
      ? [row, { ...row, id: randomUUID(), executionState: state }] : value;
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("prepare");
  });

  it("blocks active workers even when the session projection is stale", async () => {
    const f = fixture();
    f.faults.override = (action, value) => action === "broker.status"
      ? { healthy: true, pid: oldPid, workers: { activeWorkers: 1 } } : value;
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("prepare");
  });

  it("replaces the broker past other sessions only when the request says so", async () => {
    const f = fixture();
    const prepared: unknown[] = [];
    const connect = f.host.connect.bind(f.host);
    f.host.connect = async () => {
      const client = await connect();
      const request = client.request.bind(client);
      client.request = async (method, params, options) => {
        if (method === "strigoi.maintenance" && (params as { action: string }).action === "prepare") prepared.push(params);
        return request(method, params, options);
      };
      return client;
    };
    f.faults.override = (action, value) => action === "session.list" ? [row, { ...row, id: randomUUID() }]
      : action === "broker.status" ? { ...value as object, workers: { activeWorkers: 4 } } : value;
    const request = { requestId, action: "rebuild-and-restart" as const };
    expect(await maintain({ ...request, stopOtherSessions: true }, f.host)).toMatchObject({ outcome: "completed", ...resident });
    expect(prepared).toEqual([{ action: "prepare", requestId, stopOtherSessions: true, approval: {
      kind: "operator-request", quote: "cyberdeck strigoi maintain --confirm-rebuild-and-restart --stop-other-sessions" } }]);
    // The recorded scope belongs to the request ID, in both directions.
    expect(await maintain(request, f.host)).toMatchObject({ outcome: "held" });
  });

  it("never drops the resident's own evidence when other sessions are accepted", async () => {
    const f = fixture();
    f.faults.override = (action, value) => action === "session.list" ? [{ ...row, id: randomUUID() }] : value;
    expect((await maintain({ requestId, action: "rebuild-and-restart", stopOtherSessions: true }, f.host)).outcome).toBe("held");
    expect(f.events).not.toContain("prepare");
  });

  it("aborts without shutdown if a new live session appears while building", async () => {
    const f = fixture();
    f.faults.override = (action, value) => action === "session.list" && f.events.includes("build")
      ? [row, { ...row, id: randomUUID() }] : value;
    expect(await f.request()).toMatchObject({ outcome: "aborted", brokerPid: oldPid });
    expect(f.events).toContain("abort");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it.each(["build", "verifyStaging"] as const)("retains the original and aborts after %s failure", async method => {
    const f = fixture();
    f.host[method] = () => { throw new Error("private log detail"); };
    const report = await f.request();
    expect(report.outcome).toBe("aborted");
    expect(JSON.stringify(report)).not.toContain("private log detail");
    expect(f.events).not.toContain("broker.shutdown");
    expect(f.events).not.toContain("install");
    expect(f.events).toContain("abort");
  });

  it("never stops a process whose binary changed", async () => {
    const f = fixture();
    f.host.verifyStaging = () => { f.faults.imageMismatch = true; };
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it("requires a different verified rollback image before preparing", async () => {
    const f = fixture();
    f.host.preflight = () => original;
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("prepare");
  });

  it("requires independent liveness again after build", async () => {
    const f = fixture();
    f.host.verifyStaging = () => { f.faults.deadSupervisor = true; };
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it("never interprets socket loss during shutdown as permission to start", async () => {
    const f = fixture();
    f.faults.override = (action, value) => {
      if (action === "broker.shutdown") throw new Error("socket disconnected");
      return value;
    };
    expect((await f.request()).outcome).toBe("held");
    expect((await f.request()).outcome).toBe("held");
    expect(f.events.filter(x => x === "broker.shutdown")).toHaveLength(1);
    expect(f.events).not.toContain("install");
  });

  it("aborts on a definite native shutdown refusal without replacing anything", async () => {
    const f = fixture();
    f.faults.refusal = true;
    const report = await f.request();
    expect(report).toMatchObject({ outcome: "aborted", brokerPid: oldPid });
    expect(JSON.stringify(report)).not.toContain("private refusal details");
    expect(f.events).toContain("abort");
    expect(f.events).not.toContain("install");
    expect(f.events).not.toContain("launch");
  });

  it.each(["CONTROL_PLANE_TIMEOUT", "BROKER_DISCONNECTED"])("holds on ambiguous shutdown error %s", async code => {
    const f = fixture();
    f.faults.override = (action, value) => {
      if (action === "broker.shutdown") throw new RpcError(code, "uncertain");
      return value;
    };
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("abort");
    expect(f.events).not.toContain("install");
  });

  it("will not install while the old PID or socket might still exist", async () => {
    const f = fixture();
    f.host.waitStopped = async () => { throw new MaintenanceHold("uncertain"); };
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("install");
  });

  it("rolls back only after definite failure and proves restoration on the known-good binary", async () => {
    const f = fixture();
    f.faults.launch = rollback => rollback;
    expect(await f.request()).toMatchObject({ outcome: "rolled-back", previousBrokerPid: oldPid, brokerPid: rollbackPid });
    expect(f.events.filter(x => ["install", "launch", "restore", "rollback-launch", "abort", "adopt"].includes(x)))
      .toEqual(["install", "launch", "restore", "rollback-launch", "abort"]);
    expect((await f.request()).outcome).toBe("rolled-back");
    expect(f.events.filter(x => x === "launch")).toHaveLength(1);
  });

  it("does not loop or retry when even the known-good launch fails", async () => {
    const f = fixture();
    f.faults.launch = () => false;
    expect((await f.request()).outcome).toBe("held");
    expect((await f.request()).outcome).toBe("held");
    expect(f.events.filter(x => x === "rollback-launch")).toHaveLength(1);
  });

  it.each(["status", "adopt", "strigoi.inspect", "broker.status"])("refuses success on wrong post-start %s proof", async method => {
    const f = fixture();
    f.faults.override = (action, value) => {
      if (!f.events.includes("launch") || action !== method) return value;
      if (method === "strigoi.inspect") return { ...value as object, readiness: "held" };
      return { ...value as object, pid: oldPid, generation: 3 };
    };
    expect((await f.request()).outcome).toBe("held");
    expect(f.events.filter(x => x === "broker.shutdown")).toHaveLength(1);
    expect(f.events).not.toContain("restore");
  });

  it.each(["detached", "built", "draining", "stopped", "launched", "adopting"] as const)("reconciles an interruption at %s exactly once", async interrupted => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === interrupted) throw new Error("simulated interruption"); };
    expect((await f.request()).outcome).toBe("held");
    f.faults.afterSave = () => {};
    expect((await f.request()).outcome).toBe("completed");
    for (const action of ["prepare", "build", "broker.shutdown", "launch", "adopt"]) {
      expect(f.events.filter(x => x === action)).toHaveLength(1);
    }
  });

  it.each(["prepare", "adopt"])("reconciles lost %s reply via status without a duplicate mutation", async lost => {
    const f = fixture();
    f.faults.override = (action, value) => { if (action === lost) throw new Error("lost"); return value; };
    expect((await f.request()).outcome).toBe("held");
    expect((await f.request()).outcome).toBe("completed");
    expect(f.events.filter(x => x === lost)).toHaveLength(1);
  });

  it("status and abort cannot initiate maintenance or take over a different ID", async () => {
    const f = fixture();
    expect((await f.request("status")).outcome).toBe("held");
    expect((await f.request("abort")).outcome).toBe("held");
    expect(f.events).toEqual([]);
    f.faults.afterSave = step => { if (step === "detached") throw new Error("interrupted"); };
    await f.request();
    f.faults.afterSave = () => {};
    expect((await maintain({ ...run, requestId: randomUUID() }, f.host)).outcome).toBe("held");
    expect((await f.request("status")).outcome).toBe("detached");
    expect((await f.request("abort")).outcome).toBe("aborted");
    expect(f.events).not.toContain("build");
    expect(f.events).not.toContain("broker.shutdown");
  });

  it("an explicit abort after verified shutdown restores the original instead of launching the candidate", async () => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === "stopped") throw new Error("interrupted"); };
    await f.request();
    f.faults.afterSave = () => {};
    expect((await f.request("abort")).outcome).toBe("rolled-back");
    expect(f.events).not.toContain("launch");
  });

  it("does not turn a crash before child PID registration into a second launch", async () => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === "launching") throw new Error("interrupted"); };
    expect((await f.request()).outcome).toBe("held");
    f.faults.afterSave = () => {};
    expect((await f.request()).outcome).toBe("held");
    expect((await f.request("abort")).outcome).toBe("held");
    expect(f.events).not.toContain("launch");
    expect(f.events).not.toContain("restore");
  });

  it("allows explicit recovery of a recorded dead child before adoption", async () => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === "launched") throw new Error("interrupted"); };
    expect((await f.request()).outcome).toBe("held");
    f.faults.afterSave = () => {};
    f.loseChild();
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("restore");
    expect((await f.request("abort")).outcome).toBe("rolled-back");
    expect(f.events.filter(x => x === "rollback-launch")).toHaveLength(1);
  });

  it("cannot roll back when a recorded startup may still be running", async () => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === "launched") throw new Error("interrupted"); };
    await f.request();
    f.faults.unavailable = true;
    expect((await f.request("abort")).outcome).toBe("held");
    expect(f.events).not.toContain("restore");
  });

  it("rejects PID reuse across an interrupted adoption", async () => {
    const f = fixture();
    f.faults.afterSave = step => { if (step === "adopting") throw new Error("interrupted"); };
    await f.request();
    const originalStamp = f.host.processStamp;
    f.host.processStamp = (pid, image) => pid === newPid ? "different-start" : originalStamp(pid, image);
    f.faults.afterSave = () => {};
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).not.toContain("adopt");
  });

  it("does not downgrade ready to passive during adoption", async () => {
    const f = fixture();
    f.faults.override = (action, value) => action === "strigoi.inspect" && f.events.includes("launch")
      ? { ...value as object, readiness: "passive" } : value;
    expect((await f.request()).outcome).toBe("held");
    expect(f.events).toContain("adopt");
  });

  it("status can independently confirm a detach after the prepare reply was lost", async () => {
    const f = fixture();
    f.faults.override = (action, value) => { if (action === "prepare") throw new Error("lost"); return value; };
    expect((await f.request()).outcome).toBe("held");
    expect((await f.request("status")).outcome).toBe("detached");
    expect(f.events).not.toContain("build");
    expect(f.events).not.toContain("broker.shutdown");
  });
});
