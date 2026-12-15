import { createHash, randomUUID } from "node:crypto";
import { chmod, mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { Duplex } from "node:stream";
import { test, expect } from "vitest";
import { digest } from "./digest.js";
import { withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { repo } from "./process.js";
import { verifyIndex, WriteProofs } from "./proofs.js";
import { scenarios, scenarioSchema, send } from "./scenario.js";
import { Wire } from "./wire.js";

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
      const reads = spec.requests.slice(i + 1).some(r => phases.get(r.method) === 1 && !r.error);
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

test("hold polling records the final inspection once and keeps real wire correlation", async () => {
  const { spec } = (await scenarios(2, "p2-resume"))[0]!;
  const final = spec.requests[1]!;
  expect(scenarioSchema.safeParse({ ...spec, requests: [final, final] }).success).toBe(false);
  const ids: number[] = [];
  const io = new Duplex({ read() {}, write(chunk, _, done) {
    const { id } = JSON.parse(String(chunk));
    ids.push(id);
    const state = id === 1 ? {} : { hold: { code: "launch-ownership-unresolved" } };
    this.push(JSON.stringify({ type: "response", id, ok: true, result: { state } }) + "\n");
    done();
  } });
  const wire = new Wire(io);
  try {
    const { responses } = await send(wire, { ...spec, requests: [final] }, true);
    expect(ids).toEqual([1, 2]);
    expect(responses.map(r => r.id)).toEqual([1]);
  } finally { wire.close(); }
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
