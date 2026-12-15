import { createHash, randomUUID } from "node:crypto";
import { access, mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { Duplex } from "node:stream";
import { expect, test } from "vitest";
import { differences } from "./diff.js";
import { digest } from "./digest.js";
import { withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { command, repo } from "./process.js";
import { scenarios, send } from "./run.js";
import { Wire } from "./wire.js";

test("normalization preserves identity, references, types, revision, inputs and fixture IDs", () => {
  const n = new Normalizer("/tmp/home");
  const a = randomUUID(), b = randomUUID(), fixed = "00000000-0000-4000-8000-000000000002";
  const record = n.value({ z: a, a: [b, a, fixed], version: a + ":7", p: "/private/tmp/home/dir",
    first: { pid: 0 }, pid: 83, elapsedMs: 180, timeoutMs: 200, at: "2026-03-04T10:01:02Z",
    timestamp: 1_798_535_000_000, cursor: 9, data: null, error: "Unknown " + a });
  expect(record).toEqual({ z: "<uuid-2>", a: ["<uuid-1>", "<uuid-2>", fixed], version: "<uuid-2>:7",
    p: "<home>/dir", first: { pid: 0 }, pid: "<pid>", elapsedMs: "<duration>", timeoutMs: 200, at: "<time>",
    timestamp: "<time>", cursor: 9, data: null, error: "Unknown <uuid-2>" });
  expect(n.disk('{"id":"' + a + '", "pid":321}\n')).toBe('{"id":"<uuid-2>", "pid":"<pid>"}\n');
  expect(n.text("oldest 186900s)")).toBe("oldest <duration>s)");
  expect(n.value({ stalledForSeconds: 100, detail: "No observed turn progress for 100s" }))
    .toEqual({ stalledForSeconds: "<duration>", detail: "No observed turn progress for <duration>s" });
});

test("capture is independent of object insertion order but keeps arrays ordered", () => {
  const n = () => new Normalizer("/tmp/a");
  const a = randomUUID(), b = randomUUID();
  expect(n().value({ x: a, y: b, z: [b, a] })).toEqual(n().value({ y: a, z: [a, b], x: b }));
  expect(n().value([2, 1])).not.toEqual(n().value([1, 2]));
  expect(n().value({ durationMs: "3" })).not.toEqual(n().value({ durationMs: 3 }));
});

test("diff reports escaped JSON pointers, absent keys, nested types, late mismatches and truncation", () => {
  expect(differences({ b: 4, a: [1] }, { a: [1], b: 4 })).toEqual([]);
  expect(differences({ "a/b~": [1, null], b: {} }, { "a/b~": [true], b: [], c: 2 })).toEqual([
    "/a~1b~0/0 expected 1, got true", "/a~1b~0/1 expected null, got <missing>",
    "/b expected {}, got []", "/c expected <missing>, got 2",
  ]);
  const long = "x".repeat(800);
  expect(differences(long + "!", long + "?")[0]).toMatch(/char 800.*!.*\?/);
  expect(differences([1, 2], [], 1)).toHaveLength(1);
});

test("state digest detects reordered fields, whitespace, torn lines, binary changes and extra files", async () => {
  const snapshot = (line: string, binary = 255, extra = false) => withSeed("empty", async box => {
    await writeFile(join(box.state, "a.jsonl"), line.replace("HOME", box.home));
    await writeFile(join(box.state, "b.bin"), Buffer.from([0, binary]));
    if (extra) await writeFile(join(box.state, "extra"), "");
    return digest(box.state, new Normalizer(box.home));
  });
  const a = '{"home":"HOME","pid":77}\n';
  const base = await snapshot(a);
  expect(await snapshot(a.replace("77", "901"))).toEqual(base);
  for (const other of [a.trimEnd(), a.replace("77", " 77"), '{"pid":77,"home":"HOME"}\n']) {
    expect(differences(base, await snapshot(other))[0]).toContain("/files/a.jsonl");
  }
  expect(differences(base, await snapshot(a, 254, true))).toHaveLength(2);
});

test("activity digest verifies the SQLite observation and raw frame hash before normalizing time", async () => {
  const snapshot = (observedAt: string, fault?: "hash" | "observed") => withSeed("empty", async box => {
    const dir = join(box.state, "activity");
    await mkdir(dir);
    const line = JSON.stringify({ sequence: 1, observedAt }) + "\n";
    await writeFile(join(dir, "activity.jsonl"), line);
    const db = new DatabaseSync(join(dir, "activity-index.sqlite"));
    try {
      db.exec("CREATE TABLE activity(sequence, segment, offset, bytes, observed, frameHash); CREATE TABLE retired(source, proof)");
      db.prepare("INSERT INTO activity VALUES (1, 0, 0, ?, ?, ?)").run(Buffer.byteLength(line),
        fault === "observed" ? 0 : Date.parse(observedAt),
        createHash("sha256").update(fault === "hash" ? "" : line).digest());
    } finally { db.close(); }
    return digest(box.state, new Normalizer(box.home));
  });
  const t = "2026-12-01T10:00:00.000Z";
  expect(await snapshot(t)).toEqual(await snapshot("2026-12-15T10:00:00.000Z"));
  await expect(snapshot(t, "hash")).rejects.toThrow("index mismatch at sequence 1");
  await expect(snapshot(t, "observed")).rejects.toThrow("index mismatch at sequence 1");
});

test("generated state uses a fresh private HOME, no ambient credentials and deterministic seed", async () => {
  const snapshot = () => withSeed("small", async box => {
    expect(box.socket).toBe(join(box.home, "broker.sock"));
    expect(box.state.startsWith(box.home + "/")).toBe(true);
    expect(box.env).not.toHaveProperty("CODEX_HOME");
    expect(command("rust", "./binary", box.socket).args).toEqual(["--socket", box.socket]);
    expect(command("ts", undefined, box.socket).args.join(" ")).toContain("private-socket.mjs");
    return digest(box.state, new Normalizer(box.home));
  });
  expect(await snapshot()).toEqual(await snapshot());
});

test("wire handles split UTF-8, unsolicited frames, out-of-order replies and version reuse", async () => {
  const io = new Duplex({ read() {}, write(chunk, _encoding, done) {
    const { id, params } = JSON.parse(String(chunk));
    if (id === 2) {
      const both = Buffer.from('\n{"type":"fleet-invalidated"}\n{"type":"response","ok":true,"id":2,"result":{"version":"雪"}}\n'
        + '{"type":"response","ok":true,"id":1,"result":"A"}\n');
      const split = both.indexOf("雪") + 1;
      io.push(both.subarray(0, split)); io.push(both.subarray(split));
    } else if (id === 3) io.push(JSON.stringify({ type: "response", id, ok: true, result: params.version }) + "\n");
    done();
  } });
  const wire = new Wire(io);
  try {
    const { responses, pushes } = await send(wire, { phase: 1, seed: "empty", requests: [
      { method: "fleet.snapshot", params: {}, concurrency: 2 },
      { method: "fleet.snapshot", params: { version: "$previous.version" }, concurrency: 1 },
    ] }, true);
    expect(responses.map(r => r.result)).toEqual(["A", { version: "雪" }, "雪"]);
    expect(pushes).toEqual([{ type: "fleet-invalidated" }]);
  } finally { wire.close(); }
});

test("unexpected errors cannot become a golden", async () => {
  const io = new Duplex({ read() {}, write(_chunk, _encoding, done) {
    this.push('{"type":"response","ok":false,"id":1,"error":{"code":"OOPS","message":"bad"}}\n'); done();
  } });
  const wire = new Wire(io);
  try {
    await expect(send(wire, { phase: 1, seed: "empty", requests: [{ method: "session.list", params: {}, concurrency: 1 }] }, true))
      .rejects.toThrow("OOPS");
  } finally { wire.close(); }
});

test("all dispatch names, storage references and Phase 1 read branches are covered", async () => {
  const catalog = JSON.parse(await readFile(join(repo, "docs/architecture/rust-port/methods.json"), "utf8"));
  const storage = JSON.parse(await readFile(join(repo, "docs/architecture/rust-port/storage.json"), "utf8"));
  expect(catalog.source).toBe(storage.source);
  const stores = new Set<string>(catalog.volatileStores);
  const paths = new Set<string>();
  for (const { store, path, owner, format, fsync, phase1, migration, codec } of storage.files) {
    expect(paths.has(path), path).toBe(false);
    paths.add(path);
    stores.add(store);
    expect([format, fsync].every(Boolean)).toBe(true);
    expect(["read", "startup", false]).toContain(phase1);
    await access(join(repo, owner));
    for (const ref of [migration, codec]) if (ref?.endsWith(".ts")) await access(join(repo, ref));
  }
  const handlers = join(repo, "src/broker/server");
  const names: string[] = [];
  for (const file of await readdir(handlers)) {
    if (!file.endsWith("-methods.ts")) continue;
    const source = await readFile(join(handlers, file), "utf8");
    for (const match of source.matchAll(/^\s*"([^"]+)": async /gm)) names.push(match[1]!);
    if (file === "strigoi-methods.ts") {
      for (const match of source.matchAll(/\["(\w+)", "(?:enabled|disabled|suspended)"\]/g)) names.push("strigoi." + match[1]);
    }
  }
  expect(catalog.methods.map((m: { name: string }) => m.name).sort()).toEqual(names.sort());
  const cases = await scenarios(1);
  const covered = new Set(cases.flatMap(c => c.spec.requests.map(r => r.method)));
  for (const { phase, readPhase, name, params, result, errors, reads, writes, mutates } of catalog.methods) {
    expect(params).toBeDefined();
    expect(result.length).toBeGreaterThan(0);
    expect(errors).toBeInstanceOf(Array);
    expect(mutates).toBe(writes.length > 0);
    for (const store of [...reads, ...writes]) expect(stores.has(store), name + " " + store).toBe(true);
    if (phase === 1 || readPhase === 1) expect(covered.has(name), name).toBe(true);
  }
  expect(cases.some(c => c.spec.seed === "big")).toBe(true);
});
