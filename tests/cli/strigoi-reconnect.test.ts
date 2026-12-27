import { randomUUID } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it } from "vitest";
import { reconnect } from "../../src/cli/strigoi-reconnect.js";

const roots: string[] = [];
afterEach(() => { for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true }); });

/** Follows the native supervisor: one reserved ID, which survives a broken stream. */
function fixture(reserved?: string) {
  const state = realpathSync(mkdtempSync(join(tmpdir(), "cdr-")));
  roots.push(state);
  chmodSync(state, 0o700);
  const directory = join(state, "strigoi-maintenance");
  mkdirSync(directory, { mode: 0o700 });
  const resident = { sessionId: randomUUID(), incarnation: 35, generation: 1 };
  const world = { owned: false, reserved, loseAdopt: false, imposter: false, calls: [] as string[] };
  const channel = {
    close() {},
    async request(method: string, raw: unknown) {
      const params = raw as { action: string; requestId: string };
      if (method === "strigoi.inspect") {
        return { ownership: world.owned ? "owned" : "unknown", readiness: world.owned ? "ready" : "held",
          state: { desired: "enabled", incarnation: 35, activeGeneration: 1, activeBinding: { sessionId: resident.sessionId } } };
      }
      world.calls.push(params.action);
      expect(readFileSync(join(state, `maintenance-${params.requestId}.operator`), "utf8")).toBe(String(process.pid));
      const base = { ...resident, requestId: params.requestId, brokerPid: 4242 };
      if (params.action === "prepare") world.reserved ??= params.requestId;
      if (world.reserved !== params.requestId) return { ...base, phase: "held", ready: false, reason: "supervisor-unverified" };
      if (params.action === "adopt") {
        world.owned = true;
        if (world.loseAdopt) { world.loseAdopt = false; world.owned = false; throw new Error("lost"); }
      }
      return { ...base, ...(world.imposter && { incarnation: 36 }), phase: world.owned ? "attached" : "detached", ready: true };
    },
  };
  const receipt = (requestId: string, change: object = {}, at = 1000) => {
    const image = (inode: string) => ({ inode, digest: "a".repeat(64) });
    const path = join(directory, `${requestId}.json`);
    writeFileSync(path, JSON.stringify({ version: 1, requestId, scope: "b".repeat(64), previousBrokerPid: 100,
      previousStamp: "then", original: image("1:1"), backup: image("1:2"), staged: image("1:3"), childPid: 200,
      resident: { ...resident, providerPid: 300, readiness: "ready" }, supervisor: { pid: 400, stamp: "then" },
      rollback: false, step: "completed", ...change }), { mode: 0o600 });
    utimesSync(path, at, at);
  };
  return { state, directory, resident, world, receipt, run: () => reconnect({ state, connect: async () => channel }) };
}

it("claims a stream with the ID of the last completed maintenance", async () => {
  const id = randomUUID();
  const f = fixture(id);
  f.receipt(randomUUID(), {}, 500);
  f.receipt(id, {}, 1000);
  f.receipt(randomUUID(), { step: "held", supervisor: undefined, staged: undefined, childPid: undefined }, 2000);
  f.receipt(randomUUID(), { resident: { ...f.resident, incarnation: 34, providerPid: 300, readiness: "ready" } }, 3000);
  expect(await f.run()).toEqual({ outcome: "reconnected", ...f.resident, readiness: "ready" });
  expect(f.world.calls).toEqual(["status", "adopt", "status"]);
  expect(existsSync(join(f.state, `maintenance-${id}.operator`))).toBe(false);
});

it("records a first request, and reuses it after a lost answer or a second closed broker", async () => {
  const f = fixture();
  f.world.loseAdopt = true;
  await expect(f.run()).rejects.toThrow("lost");
  const { reserved } = f.world;
  expect((await f.run()).outcome).toBe("reconnected");
  f.world.owned = false;
  expect((await f.run()).outcome).toBe("reconnected");
  expect(f.world.reserved).toBe(reserved);
});

it("reserves the recorded ID when the first attempt never reached the supervisor", async () => {
  const f = fixture();
  const requestId = randomUUID();
  writeFileSync(join(f.directory, "reconnect.json"), JSON.stringify({ requestId, resident: f.resident }), { mode: 0o600 });
  expect((await f.run()).outcome).toBe("reconnected");
  expect(f.world.calls).toEqual(["status", "prepare", "adopt", "status"]);
  expect(f.world.reserved).toBe(requestId);
});

it("does nothing when Strigoi is already connected", async () => {
  const f = fixture();
  f.world.owned = true;
  expect((await f.run()).outcome).toBe("already-connected");
  expect(f.world.calls).toEqual([]);
});

it("refuses an unfinished maintenance, an unknown operation and a changed identity", async () => {
  const unfinished = fixture();
  unfinished.receipt("current", { requestId: randomUUID(), step: "launched" });
  await expect(unfinished.run()).rejects.toThrow("unfinished");
  expect(unfinished.world.calls).toEqual([]);

  const foreign = fixture(randomUUID());
  await expect(foreign.run()).rejects.toThrow("refused to prepare: supervisor-unverified");
  expect(foreign.world.calls).toEqual(["prepare"]);

  const imposter = fixture();
  imposter.world.imposter = true;
  await expect(imposter.run()).rejects.toThrow("could not be verified");
  expect(imposter.world.calls).toEqual(["prepare"]);
});
