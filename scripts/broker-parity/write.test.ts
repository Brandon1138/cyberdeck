import { createHash, randomUUID } from "node:crypto";
import { chmod, mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { Duplex } from "node:stream";
import { test, expect, vi } from "vitest";
import { digest } from "./digest.js";
import { reservation, withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { repo } from "./process.js";
import { verifyIndex, WriteProofs } from "./proofs.js";
import { checkResponse, scenarios, scenarioSchema, send } from "./scenario.js";
import { Wire } from "./wire.js";

// First entry is the success read and its required assertion. Additional
// methods cover the read after a refusal. Pinning has no read RPC.
const visibility: Record<string, [string, string, ...string[]]> = {
  "activity.pin": ["activity.read", "digest-only", "activity.health"],
  "agent.attention.arm": ["agent.notifications.read", "attention.statement.objective", "agent.notifications.peek"],
  "agent.attention.cancel": ["agent.notifications.read", "ATTENTION_CANCELLED", "agent.notifications.peek"],
  "agent.lease.control": ["fleet.workerCoordination", "0.leaseHealth", "agent.worker.events"],
  "agent.notifications.configure": ["agent.notifications.read", "policy.quietMinutes", "agent.notifications.peek"],
  "agent.notifications.notice": ["agent.notifications.peek", "notice.pending"],
  "agent.strigoi.acknowledge": ["strigoi.inspect", "state.continuityReceipts.0.mutationId"],
  "agent.strigoi.checkpoint": ["agent.strigoi.read", "refusal-only"],
  "agent.strigoi.renew": ["strigoi.inspect", "refusal-only"],
  "agent.worker.wait": ["agent.notifications.peek", "notice.pending", "agent.notifications.read"],
  "agent.workflow.cancel": ["agent.workflow.list", "0.status"],
  "agent.workflow.create": ["workflow.list", "0.name", "agent.workflow.list"],
  "fleet.folderDisposition.set": ["fleet.folderDispositions", "/fixture/project.collapsed"],
  "fleet.instruction.withdraw": ["agent.instruction.list", "2.status"],
  "fleet.nvimLayout.set": ["fleet.nvimLayout", ""],
  "fleet.preference.set": ["fleet.preferences", "/fixture/project.model"],
  "fleet.reattach": ["fleet.reattach", "status", "fleet.snapshot"],
  "fleet.visit.set": ["fleet.visit", "view"],
  "fleet.workerHandoff": ["fleet.workerCoordination", "refusal-only"],
  "job.acknowledgeReport": ["job.reportBacks", "0.state", "job.list"],
  "job.report": ["job.get", "record.lifecycle.status", "job.reportBacks"],
  "orchestrator.cavemanWorkers": ["orchestrator.cavemanWorkers", "enabled", "fleet.snapshot"],
  "orchestrator.fableWorkers": ["agent.actor.describe", "capabilities.8", "fleet.orchestratorOwnership"],
  "orchestrator.peerCreate": ["agent.actor.describe", "capabilities.6", "fleet.orchestratorOwnership"],
  "orchestrator.reset": ["agent.actor.describe", "bound", "fleet.orchestratorOwnership"],
  "session.delete": ["session.snapshot", "SESSION_NOT_FOUND", "session.list", "thread.list"],
  "session.project.set": ["session.list", "2.projectRoot", "thread.list"],
  "session.rename": ["session.list", "2.name", "thread.list"],
  "session.reorder": ["session.list", "3.displayOrder", "thread.list"],
  "session.togglePin": ["session.list", "2.pinned", "thread.list"],
  "strigoi.disable": ["strigoi.inspect", "state.desired"],
  "strigoi.renew": ["strigoi.inspect", "state.revision"],
  "strigoi.resume": ["strigoi.inspect", "state.hold.code"],
  "strigoi.suspend": ["strigoi.inspect", "state.desired"],
  "worker.event.submit": ["agent.worker.events", "events.1.eventId"],
  "workflow.cancel": ["workflow.list", "0.cancelledReason", "agent.workflow.list"],
};

test("phase 2 covers the complete inventory, including refusals and subsequent phase 1 reads", async () => {
  const { methods } = JSON.parse(await readFile(join(repo, "docs/architecture/rust-port/methods.json"), "utf8")) as {
    methods: { name: string; phase: number }[];
  };
  const phases = new Map(methods.map(m => [m.name, m.phase]));
  const cases = (await scenarios(2)).filter(c => c.spec.phase === 2);
  const successes = new Set<string>(), refusals = new Set<string>();
  for (const { name, spec } of cases) {
    for (const [i, step] of spec.requests.entries()) {
      const { method, error } = step;
      expect([1, 2], method).toContain(phases.get(method));
      if (phases.get(method) !== 2) continue;
      const [read, assertion, ...others] = visibility[method]!;
      const later = spec.requests.slice(i + 1);
      const reads = later.some(r => phases.get(r.method) === 1 && !r.error && [read, ...others].includes(r.method));
      expect(reads, name + " " + method).toBe(true);
      if (error) { refusals.add(method); continue; }
      const params = step.params as Record<string, unknown>;
      // Never count a read-only toggle, domain refusal or lease preview as a positive write.
      if (method.startsWith("orchestrator.") && method !== "orchestrator.reset" && !("enabled" in params)) continue;
      if (method === "agent.notifications.configure" && !params.policy) continue;
      if (method === "agent.lease.control" && step.expect?.["results.0.code"] !== "RELEASED") continue;
      if (method === "worker.event.submit" && step.expect?.code !== "accepted") continue;
      if (method === "job.report" && step.expect?.status !== "settled") continue;
      if (method === "fleet.reattach" && step.expect?.status !== "stale") continue;
      if (method === "fleet.instruction.withdraw" && step.expect?.outcome !== "CANCELLED") continue;
      const observation = later.find(r => r.method === read);
      expect(observation, method).toBeDefined();
      if (assertion === "digest-only") expect(method).toBe("activity.pin");
      else if (observation?.error) expect(observation.error).toBe(assertion);
      else expect(Object.hasOwn(observation?.expect ?? {}, assertion), method).toBe(true);
      successes.add(method);
    }
  }
  const writes = methods.filter(m => m.phase === 2).map(m => m.name);
  expect([...refusals].sort()).toEqual(writes.sort());
  // Quiescence freezes the active resident before listen. Only recovery adoption
  // has an admission route while its provider is absent.
  expect(writes.filter(m => !successes.has(m))).toEqual([
    "agent.strigoi.checkpoint", "agent.strigoi.renew", "fleet.workerHandoff",
  ]);
});

test("a second valid notice is suppressed before acknowledgment while all four items remain pending", async () => {
  const { spec } = (await scenarios(2, "p2-notice"))[0]!;
  const [first, repeat, peek] = spec.requests;
  expect(first).toMatchObject({ method: "agent.notifications.notice", expect: { "notice.pending": 4 } });
  expect(repeat).toMatchObject({ method: first!.method, params: first!.params, expectEmpty: true });
  expect(peek).toMatchObject({ method: "agent.notifications.peek", params: first!.params, expect: { "notice.pending": 4 } });
  expect(spec.requests.findIndex(s => s.method === "agent.notifications.read" &&
    Object.hasOwn(s.params as object, "acknowledgeThrough"))).toBeGreaterThan(2);
  const frame = { type: "response" as const, id: 2, ok: true };
  checkResponse(repeat!, { ...frame, result: {} });
  for (const result of [{ notice: { pending: 4 } }, [], null, undefined]) {
    expect(() => checkResponse(repeat!, { ...frame, result })).toThrow("empty object");
  }
});

test("scenario validation rejects ambiguous references and preserves malformed RPC inputs", () => {
  const first = { method: "create", params: {} };
  const check = (requests: unknown[]) => scenarioSchema.safeParse({ phase: 2, seed: "empty", requests });
  const dependent = { method: "cancel", params: { runId: "$result.0.id" } };
  expect(check([dependent]).success).toBe(false);
  expect(check([{ ...first, concurrency: 2 }, dependent]).success).toBe(false);
  expect(check([{ ...first, error: "REFUSED" }, dependent]).success).toBe(false);
  expect(check([{ ...first, error: "REFUSED", expect: { saved: true } }]).success).toBe(false);
  expect(check([first, { method: "cancel", params: { runId: "$result.0.missing" } }]).success).toBe(false);
  expect(check([{ ...first, params: null, error: "INVALID_REQUEST" }]).data?.requests[0]?.params).toBeNull();
});

function inspection(held: boolean) {
  const state = { transition: { ...reservation, recoveryAttempts: 0 }, desired: "enabled",
    retainedSessionIds: [reservation.successor.sessionId], revision: held ? 3 : 2,
    ...held ? { hold: { code: "launch-ownership-unresolved" } } : {} };
  return { state, ownership: "unknown", readiness: "held" };
}

test("hold polling records the final inspection once and keeps real wire correlation", async () => {
  const { spec } = (await scenarios(2, "p2-resume"))[0]!;
  const final = spec.requests[1]!;
  expect(scenarioSchema.safeParse({ ...spec, requests: [final, final] }).success).toBe(false);
  const ids: number[] = [];
  const io = new Duplex({ read() {}, write(chunk, _, done) {
    const { id } = JSON.parse(String(chunk));
    ids.push(id);
    this.push(JSON.stringify({ type: "response", id, ok: true, result: inspection(id > 1) }) + "\n");
    done();
  } });
  const wire = new Wire(io);
  try {
    const { responses } = await send(wire, { ...spec, requests: [final] }, true);
    expect(ids).toEqual([1, 2]);
    expect(responses.map(r => r.id)).toEqual([1]);
  } finally { wire.close(); }
});

test("a later hold cannot hide an invalid reservation, ownership or readiness", async () => {
  const { spec } = (await scenarios(2, "p2-resume"))[0]!;
  const initial = inspection(false);
  for (const change of [{ state: {} }, { ownership: "owned" }, { readiness: "ready" },
    { state: { ...initial.state, transition: { ...initial.state.transition, successor: undefined } } }]) {
    const request = vi.fn().mockResolvedValueOnce({ id: 1, ok: true, result: { ...initial, ...change } })
      .mockResolvedValueOnce({ id: 2, ok: true, result: inspection(true) });
    await expect(send({ request } as unknown as Wire, { ...spec, requests: spec.requests.slice(1) }, false))
      .rejects.toThrow("reserved successor");
    expect(request).toHaveBeenCalledTimes(1);
  }
});

test("the first hold request and every retry share a five second deadline", async () => {
  const { spec } = (await scenarios(2, "p2-resume"))[0]!;
  let now = 0;
  const clock = vi.spyOn(performance, "now").mockImplementation(() => now);
  try {
    for (const firstDelay of [5_001, 4_900]) {
      const request = vi.fn(async () => {
        const id = request.mock.calls.length;
        now += id === 1 ? firstDelay : 101;
        return { id, ok: true, result: inspection(firstDelay > 5_000 || id > 1) };
      });
      await expect(send({ request } as unknown as Wire, { ...spec, requests: spec.requests.slice(1) }, true))
        .rejects.toThrow("hold timeout");
      expect(request).toHaveBeenNthCalledWith(1, "strigoi.inspect", {}, 5_000);
      if (firstDelay < 5_000) expect(request).toHaveBeenNthCalledWith(2, "strigoi.inspect", {}, 100);
    }
  } finally { clock.mockRestore(); }
});

test("capture resolves the actual epoch and run ID and rejects an unexpected domain outcome", async () => {
  const id = randomUUID(), epoch = randomUUID();
  const messages: unknown[] = [];
  const io = new Duplex({ read() {}, write(chunk, _, done) {
    const req = JSON.parse(String(chunk));
    messages.push(req.params);
    this.push(JSON.stringify({ type: "response", ok: true, id: req.id, result: { id, epoch, code: "rejected" } }) + "\n");
    done();
  } });
  const wire = new Wire(io);
  try {
    const spec = scenarioSchema.parse({ phase: 2, seed: "empty", requests: [
      { method: "create", params: {} },
      { method: "arm", params: { runId: "$result.0.id" } },
      { method: "report", params: { epoch: "$result.1.epoch" }, expect: { code: "accepted" } },
    ] });
    await expect(send(wire, spec, true)).rejects.toThrow("expected accepted, got rejected");
    expect(messages).toEqual([{}, { runId: id }, { epoch }]);
  } finally { wire.close(); }
});

const hash = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");

test("write digest validates Strigoi CAS and chain head while retaining byte order and modes", async () => {
  const stateDigest = (updatedAt: string, fault?: string) => withSeed("empty", async box => {
    const path = join(box.state, "orchestration/strigoi");
    await mkdir(path, { recursive: true, mode: 0o700 });
    const state = { revision: 1, updatedAt, desired: "disabled" };
    const requestHash = hash({ expected: 0, next: state });
    const line = JSON.stringify({ revision: 1, requestHash, state }) + "\n";
    const file = join(path, "records.jsonl");
    await writeFile(file, fault === "hash" ? line.replace("disabled", "enabled") : fault === "ws" ? " " + line : line);
    await chmod(file, fault === "mode" ? 0o644 : 0o600);
    const previous = hash([]), sources = [{ copy: { artifactId: randomUUID() } }];
    const sha256 = hash({ previous, sources });
    await writeFile(join(path, "sources.jsonl"), JSON.stringify({ previous, sources, sha256 }) + "\n");
    await writeFile(join(path, "sources.jsonl.head"), JSON.stringify({ count: 1, sha256: fault === "head" ? previous : sha256 }));
    return digest(box.state, new Normalizer(box.home), true);
  });
  const at = "2026-12-15T00:00:00.000Z";
  const first = await stateDigest(at);
  expect(first).toEqual(await stateDigest("2026-12-16T00:00:00.000Z"));
  expect(first).not.toEqual(await stateDigest(at, "ws"));
  expect(first).not.toEqual(await stateDigest(at, "mode"));
  await expect(stateDigest(at, "hash")).rejects.toThrow("request hash");
  await expect(stateDigest(at, "head")).rejects.toThrow("Strigoi head");
});

test("the activity index proof and the projected submission must match their unmodified source", () => {
  const sourceKey = "coordination:report:test";
  const source = createHash("sha256").update(sourceKey).digest();
  const event = { eventId: "parity-progress", timestamp: "2026-12-14T01:02:03.456Z" };
  const submissionHash = hash(event);
  const fields = { sourceKey, sourceHash: submissionHash, coordination: { reportId: event.eventId, state: "received" } };
  const proof = Buffer.from(hash([2, fields]), "hex");
  verifyIndex({ ...fields, observedAt: event.timestamp, sequence: 1 }, source, proof);
  expect(() => verifyIndex(fields, proof, proof)).toThrow("source mismatch");
  expect(() => verifyIndex(fields, source, source)).toThrow("proof mismatch");
  const check = (sourceHash: string, corrupt = false) => {
    const proofs = new WriteProofs();
    proofs.disk("activity/activity.jsonl", JSON.stringify({ ...fields, sourceHash }) + "\n");
    const line = JSON.stringify({ events: [{ ...event, submissionHash: corrupt ? hash([]) : submissionHash }] }) + "\n";
    proofs.disk("orchestration/worker-coordination-v1.jsonl", line);
    proofs.check();
  };
  check(submissionHash);
  expect(() => check(hash([]))).toThrow("Mismatched worker activity");
  expect(() => check(submissionHash, true)).toThrow("Invalid worker event hash");
});

test("attention snapshot is recomputed from the epoch and captured cut before substitution", () => {
  const capture = (epoch: string, corrupt = false) => {
    const sessionId = "00000000-0000-4000-8000-000000000002";
    const captured = [{ sessionId, completionTurn: 1 }], gaps: unknown[] = [];
    const signals = [{ sessionId, intervention: false, blocked: false, backlog: false }];
    const snapshotId = hash({ epoch, captured, gaps, signals });
    const record = { epoch, snapshotId, coverage: { captured }, gaps };
    if (corrupt) captured[0]!.completionTurn++;
    return new Normalizer("/tmp/test").value(record);
  };
  expect(capture(randomUUID())).toEqual(capture(randomUUID()));
  expect(() => capture(randomUUID(), true)).toThrow("Invalid attention snapshot");
});
