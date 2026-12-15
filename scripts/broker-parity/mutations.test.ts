import { createHash, randomUUID } from "node:crypto";
import { appendFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { expect, test } from "vitest";
import { differences } from "./diff.js";
import { digest } from "./digest.js";
import { withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { repo } from "./process.js";
import { checkResponse, scenarios, send } from "./scenario.js";
import type { Wire } from "./wire.js";

const sha = (text: string) => createHash("sha256").update(text).digest();
const frame = { type: "response" as const, id: 2, ok: true };
const now = "2026-12-15T00:00:00.123Z";
const later = "2026-12-15T00:00:00.456Z";

test("Phase 2 compares envelope, nested result and push key order before sorting", async () => {
  const { spec } = (await scenarios(2, "preferences-write"))[0]!;
  const capture = (response: object, push = { type: "event", id: 1 }) =>
    new Normalizer("/tmp/test", spec).transcript({ responses: [response], pushes: [push] });
  const result = { saved: true, nested: [{ a: 1, b: 2 }] };
  const expected = capture({ ...frame, result });
  for (const changed of [
    capture({ id: 2, type: "response", ok: true, result }),
    capture({ ...frame, result: { ...result, nested: [{ b: 2, a: 1 }] } }),
    capture({ ...frame, result }, { id: 1, type: "event" }),
  ]) {
    expect(differences(expected, changed)[0]).toMatch(/^\/order\//);
  }
});

test("workflow TS oracle bytes reject malformed UUIDs and dates in replies and complete rows only", async () => {
  const { spec } = (await scenarios(2, "p2-workflow"))[0]!;
  const journal = "orchestration/workflow-runs.jsonl";
  const oracle = JSON.parse(await readFile(join(repo, "native/broker/tests/oracles/p2-jobs/workflows.json"), "utf8"));
  const run = oracle.calls[0].result;
  const bytes = oracle.after.find((file: { path: string }) => file.path === journal).body as string;
  const row = JSON.stringify(run);
  expect(bytes).toContain(row + "\n");
  const capture = (body: string) => withSeed(spec.seed, async box => {
    await writeFile(join(box.state, journal), body);
    const state = await digest(box.state, new Normalizer(box.home, spec, box.seedTimes), true);
    return state.files[journal];
  });
  const baseline = await capture(bytes);
  const check = (result: unknown) => checkResponse(spec.requests[0]!, { ...frame, result });
  check(run);
  for (const mutation of [
    { id: "11111111-1111-4111-0111-111111111111" }, { id: "11111111-1111-5111-8111-111111111111" },
    { createdAt: "2026-99-99T99:99:99.000Z" }, { createdAt: "2026-02-29T00:00:00.000Z" },
    { updatedAt: "2026-12-15T00:00:00Z" },
  ]) {
    const changed = { ...run, ...mutation };
    expect(() => check(changed)).toThrow("Invalid workflow");
    expect(() => checkResponse(spec.requests[1]!, { ...frame, result: [changed] })).toThrow("Invalid workflow");
    await expect(capture(bytes.replace(row, JSON.stringify(changed)))).rejects.toThrow("Invalid workflow");
  }
  expect(await capture(bytes.replace(row, " " + row))).not.toEqual(baseline);
  const tail = '{"id":"' + randomUUID() + '","createdAt":"broken"';
  expect(await capture(bytes + tail)).not.toEqual(await capture(bytes + tail.replace(/"id":"[^"]+"/, '"id":"' + randomUUID() + '"')));
});

test("renaming a catalog session cannot reset its original createdAt on the wire or in a new snapshot", async () => {
  const { spec } = (await scenarios(2, "p2-session"))[0]!;
  const capture = (reset: boolean) => withSeed(spec.seed, async box => {
    const path = join(box.state, "sessions/catalog.jsonl");
    const seed = JSON.parse((await readFile(path, "utf8")).split("\n")[2]!).record;
    const record = { ...seed, name: "Parity 雪", createdAt: reset ? now : seed.createdAt, updatedAt: now };
    await appendFile(path, JSON.stringify({ schemaVersion: 2, recordType: "session.snapshot",
      eventId: randomUUID(), persistedAt: now, snapshot: record }) + "\n");
    const n = new Normalizer(box.home, spec, box.seedTimes);
    const response = { ...frame, result: record };
    if (reset) expect(() => checkResponse(spec.requests[0]!, response)).toThrow("createdAt");
    else checkResponse(spec.requests[0]!, response);
    const transcript = n.transcript({ responses: [response], pushes: [] });
    return { transcript, catalog: (await digest(box.state, n, true)).files["sessions/catalog.jsonl"] };
  });
  const first = await capture(false), second = await capture(true);
  expect(differences(first.transcript, second.transcript)[0]).toContain("createdAt");
  expect(first.catalog).not.toEqual(second.catalog);
});

test("only generated clock fields change, leaving seeded and requested instants intact", async () => {
  const { spec } = (await scenarios(2, "p2-job"))[0]!;
  await withSeed(spec.seed, async box => {
    const n = new Normalizer(box.home, spec, box.seedTimes);
    const request = "2026-12-12T00:00:01.000Z";
    const fixed = "2026-12-12T00:00:00.010Z";
    const row = { updatedAt: request, renewedAt: fixed, summary: now, observedAt: later };
    const expected = { ...row, observedAt: "<time>" };
    expect(n.value(row)).toEqual(expected);
    expect(n.disk(JSON.stringify(row))).toEqual(JSON.stringify(expected));
  });
});

test("a self-consistent SQLite index cannot legitimize an incorrect instruction source", async () => {
  const { spec } = (await scenarios(2, "p2-withdraw"))[0]!;
  const capture = (fault?: "key" | "occurred" | "journal" | "status" | "id" | "hash") => withSeed(spec.seed, async box => {
    const instructions = join(box.state, "orchestration/instructions.jsonl");
    const queued = JSON.parse((await readFile(instructions, "utf8")).trimEnd().split("\n").at(-1)!);
    await appendFile(instructions, JSON.stringify({ ...queued, updatedAt: fault === "journal" ? later : now, status: "cancelled" }) + "\n");
    const sourceKey = "instruction:" + queued.id + ":cancelled:" + (fault === "key" ? later : now);
    const line = JSON.stringify({ sequence: 1, instructionId: fault === "id" ? queued.messageId : queued.id,
      kind: fault === "status" ? "instruction.queued" : "instruction.cancelled", sourceKey,
      occurredAt: fault === "occurred" ? later : now, observedAt: later }) + "\n";
    const dir = join(box.state, "activity");
    await mkdir(dir);
    await writeFile(join(dir, "activity.jsonl"), line);
    const db = new DatabaseSync(join(dir, "activity-index.sqlite"));
    try {
      db.exec("CREATE TABLE activity(sequence, segment, offset, bytes, observed, frameHash, source, proof); CREATE TABLE retired(source, proof)");
      db.prepare("INSERT INTO activity VALUES (1, 0, 0, ?, ?, ?, ?, NULL)").run(
        Buffer.byteLength(line), Date.parse(later), sha(line), sha(fault === "hash" ? "wrong" : sourceKey));
    } finally { db.close(); }
    return digest(box.state, new Normalizer(box.home, spec, box.seedTimes), true);
  });
  await capture();
  await expect(capture("hash")).rejects.toThrow("source mismatch");
  for (const fault of ["key", "occurred", "journal", "status", "id"] as const) {
    await expect(capture(fault)).rejects.toThrow(/instruction.*source/);
  }
});

test.each([true, false])("wait budget validation runs before aliases (recording=%s)", async recording => {
  const { spec } = (await scenarios(2, "p2-wait"))[0]!;
  const wait = { waitId: randomUUID(), state: "settled", timeoutSeconds: 5, elapsedSeconds: 0, remainingSeconds: 5, segmentSeconds: 5 };
  const capture = async (change: Partial<typeof wait>) => {
    const request = async () => ({ ...frame, result: { wait: { ...wait, ...change } } });
    const wire = await send({ request, pushes: [] } as unknown as Wire, { ...spec, requests: spec.requests.slice(0, 1) }, recording);
    return new Normalizer("/tmp/test", spec).transcript(wire);
  };
  for (const invalid of [{ remainingSeconds: 999, segmentSeconds: 999 }, { segmentSeconds: 5.1 },
    { timeoutSeconds: 999 }, { remainingSeconds: -1 }, { remainingSeconds: 0 }, { elapsedSeconds: 3 },
    { elapsedSeconds: 0.1 }, { segmentSeconds: 0 }, { elapsedSeconds: 999, remainingSeconds: 0 }]) {
    await expect(capture(invalid)).rejects.toThrow(/wait/);
  }
  await capture({ elapsedSeconds: 1 }); // two half-second values round up
  const spent = await capture({ remainingSeconds: 0, elapsedSeconds: 6, segmentSeconds: 0 });
  expect(differences(await capture({}), spent).join("\n")).toContain("remainingSeconds");
});
