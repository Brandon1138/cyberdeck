import { randomUUID } from "node:crypto";
import { appendFile, link, readFile, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { Duplex } from "node:stream";
import { expect, test } from "vitest";
import { cutPoint, recover, tear, tornLength } from "./crash.js";
import { withSeed } from "./fixtures.js";
import type { converse } from "./process.js";
import { journals, scenarios, scenarioSchema } from "./scenario.js";
import { Wire } from "./wire.js";

test("only isolated single writes with an independent read qualify for crash replay", async () => {
  const cases = await scenarios(2, undefined, true);
  expect(cases.map(c => c.spec.requests[0]!.method).sort()).toEqual(Object.keys(journals).sort());
  await expect(scenarios(2, "p2-delete", true)).rejects.toThrow("No matching");
  const write = { method: "fleet.nvimLayout.set", params: { enabled: true } };
  const read = { method: "fleet.nvimLayout", params: {} };
  const spec = { phase: 2, seed: "empty", crash: true, requests: [write, read] };
  expect(scenarioSchema.parse(spec).requests[0]?.concurrency).toBe(1);
  for (const change of [
    { phase: 1 }, { journal: "../../bad" }, { requests: [write] }, { requests: [read, write] },
    { requests: [{ ...write, concurrency: 2 }, read] }, { requests: [{ ...write, error: "REFUSED" }, read] },
    { requests: [write, { ...read, params: { id: "$result.0.id" } }] },
    { requests: [write, { ...read, params: { id: "$result.1.id" } }] },
    { requests: [{ method: "agent.notifications.configure", params: {} },
      { method: "agent.notifications.read", params: { acknowledgeThrough: 1 } }] },
  ]) expect(scenarioSchema.safeParse({ ...spec, ...change }).success).toBe(false);
});

test("cut points exclude unsafe sizes, complete writes and the previous row", () => {
  expect(cutPoint()).toEqual({ point: "torn", bytes: 4 });
  expect(cutPoint("append", "10")).toEqual({ point: "append", bytes: 10 });
  for (const text of ["0", "-1", "1.5", "1e3", "", "9007199254740992"]) expect(() => cutPoint("torn", text)).toThrow();
  expect(() => cutPoint("sent", "1")).toThrow();
  expect(() => cutPoint("other")).toThrow();
  expect(tornLength(12, 21, 3)).toBe(15);
  for (const keep of [-1, 0, 0.1, 9, 10, Infinity]) expect(() => tornLength(12, 21, keep)).toThrow();
  expect(() => tornLength(10, 9, 1)).toThrow();
});

test("stopped-journal injection keeps exact UTF-8 bytes and rejects links or multiple appends", async () => {
  await withSeed("empty", async box => {
    const path = join(box.state, "ui/test.jsonl");
    const prior = Buffer.from('{"name":"雪"}\n');
    const next = Buffer.from('{"id":"雪"}\n');
    await writeFile(path, Buffer.concat([prior, next]));
    await tear(path, prior.length, 8);
    expect(await readFile(path)).toEqual(Buffer.concat([prior, next.subarray(0, 8)]));
    await writeFile(path, Buffer.concat([prior, next, next]));
    await expect(tear(path, prior.length, 2)).rejects.toThrow("exactly one");
    const alias = path + ".link";
    await symlink(path, alias);
    await expect(tear(alias, 0, 1)).rejects.toThrow("private regular");
    await link(path, path + ".hard");
    await expect(tear(path, 0, 1)).rejects.toThrow("private regular");
    expect(await readFile(path)).toEqual(Buffer.concat([prior, next, next]));
  });
});

test("an acknowledged write without journal growth cannot record a committed recovery", async () => {
  const { spec } = (await scenarios(2, "preferences-write", true))[0]!;
  await withSeed(spec.seed, async box => {
    let kills = 0;
    const launch: typeof converse = async (_box, _impl, _cmd, work) => {
      const io = new Duplex({ read() {}, write(_chunk, _, done) {
        this.push('{"type":"response","id":1,"ok":true,"result":{"saved":true}}\n');
        done();
      } });
      const wire = new Wire(io);
      try { return await work(wire, () => { kills++; }); }
      finally { wire.close(); }
    };
    await expect(recover(box, "ts", undefined, spec, cutPoint("committed"), launch)).rejects.toThrow("No acknowledged append");
    expect(kills).toBe(1);
  });
});

test.each(["sent", "append", "committed", "torn"])("%s restarts the same implementation and retains committed acknowledgements", async point => {
  const { spec } = (await scenarios(2, "preferences-write", true))[0]!;
  await withSeed(spec.seed, async box => {
    const path = join(box.state, "ui/fleet-preferences.jsonl");
    const before = await readFile(path, "utf8");
    const row = '{"enabled":true}\n';
    const calls: string[] = [];
    const launch: typeof converse = async (target, impl, cmd, work) => {
      expect(target).toBe(box);
      expect([impl, cmd]).toEqual(["rust", "fixture"]);
      const first = calls.length === 0;
      if (!first) {
        expect(calls.at(-1)).toBe("exit");
        expect(await readFile(path, "utf8")).toBe(before + (point === "torn" ? row.slice(0, 4) : row));
      }
      const io = new Duplex({ read() {}, write(chunk, _, done) {
        const { method, id } = JSON.parse(String(chunk));
        calls.push(method);
        const result = first ? { saved: true } : point !== "torn";
        void Promise.resolve(first ? appendFile(path, row) : undefined).then(() => {
          done();
          if (!first || point === "committed" || point === "torn") {
            this.push(JSON.stringify({ type: "response", id, ok: true, result }) + "\n");
          }
        }, done);
      } });
      const wire = new Wire(io);
      try { return await work(wire, () => { calls.push("kill"); }); }
      finally { wire.close(); calls.push("exit"); }
    };
    const result = await recover(box, "rust", "fixture", spec, cutPoint(point), launch);
    expect(calls).toEqual(["fleet.nvimLayout.set", "kill", "exit", "fleet.nvimLayout", "exit"]);
    expect(result.responses.map(r => r.result)).toEqual(point === "committed" ? [{ saved: true }, true] : [point !== "torn"]);
  });
});

test("committed recovery must return the acknowledged workflow UUID", async () => {
  const { spec } = (await scenarios(2, "p2-workflow", true))[0]!;
  const run = { id: randomUUID(), status: "active", name: "Parity run",
    createdAt: "2026-12-15T00:00:00.123Z", updatedAt: "2026-12-15T00:00:00.123Z" };
  const attempt = (id: string) => withSeed(spec.seed, async box => {
    let first = true;
    const launch: typeof converse = async (_box, _impl, _cmd, work) => {
      const request = async () => {
        if (first) await appendFile(join(box.state, "orchestration/workflow-runs.jsonl"), JSON.stringify({ ...run, id }) + "\n");
        return { type: "response", id: 2, ok: true, result: first ? run : [{ ...run, id }] };
      };
      return work({ request, pushes: [] } as unknown as Wire, () => { first = false; });
    };
    return recover(box, "rust", "fixture", spec, cutPoint("committed"), launch);
  });
  expect((await attempt(run.id)).responses.map(r => r.result)).toEqual([run, [run]]);
  await expect(attempt(randomUUID())).rejects.toThrow("acknowledged ID");
});
