// Regenerate from the repo root using node --import tsx native/broker/tests/oracles/p2-coord/checkpoint.ts
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { appendFile, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { withJournalExclusivity } from "../../../../../src/persistence/journal-exclusivity.js";
import { ValidatedJournal } from "../../../../../src/persistence/validated-journal.js";
import {
  WorkerCoordinationStore, type CoordinationTransaction,
} from "../../../../../src/persistence/worker-coordination-store.js";

const stamp = "2026-12-15T00:00:00.000Z";
const id = (n: number) => "10000000-0000-4000-8000-" + n.toString().padStart(12, "0");
const output = (file: string) => join(import.meta.dirname, file);
const root = await mkdtemp(join(tmpdir(), "coord-oracle-"));
const mode = async (path: string) => (await stat(path)).mode & 0o777;

async function checkpoint(): Promise<void> {
  const state = join(root, "checkpoint");
  const fixture = "../../fixtures/store/ts/orchestration/worker-coordination-v1.jsonl";
  // A real R2 transaction containing all seven arrays, including a deep receipt.
  const source: CoordinationTransaction = JSON.parse((await readFile(output(fixture), "utf8")).split("\n")[1]!);
  const event = source.events![0]!;
  const facts = Object.fromEntries(Array.from({ length: 16 }, (_, i) => ["k" + i, "x".repeat(960)]));
  const events = Array.from({ length: 64 }, () => ({ ...event, structuredFacts: facts }));
  const middle: CoordinationTransaction = {
    ...source, events, receipts: [], audits: [],
  };
  let n = 0;
  // Grow past 64 MiB with maintenance deferred until the next real load.
  const seed = new WorkerCoordinationStore(state, {
    now: () => stamp, idFactory: () => id(++n), checkpointBytes: Number.MAX_SAFE_INTEGER,
  });
  await seed.append({
    ...source,
    handoffs: [{ ...source.handoffs![0]!, directive: "🙂".repeat(1025) + "\ud800" }],
    events: [{ ...event, summary: "🙂".repeat(513) }, ...source.events!.slice(1)],
  });
  for (let i = 0; i < 68; ++i) {
    await seed.append(i === 12 ? { ...source, events } : middle);
  }
  await seed.append({
    ...source,
    subjects: [{ ...source.subjects![0]!, lifecycle: "done" }],
    handoffs: [{ ...source.handoffs![0]!, directive: "Updated" }],
  });
  const before = await stat(seed.path);
  assert(before.size > 64 * 1024 * 1024);
  const store = new WorkerCoordinationStore(state);
  const replay = await store.load();
  assert.equal(replay.audits.length, 3);
  assert.equal(replay.subjects[0]?.lifecycle, "done");
  const directory = dirname(store.path);
  const archived = (await readdir(directory)).find(name => name.endsWith(".archive"));
  assert(archived && archived.startsWith(basename(store.path) + "."));
  const archive = join(directory, archived);
  assert.equal((await stat(archive)).ino, before.ino);
  assert.notEqual((await stat(store.path)).ino, before.ino);
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(archive)) hash.update(chunk);
  const lock = store.path + ".lock.sqlite";
  const evidence = {
    sourceBytes: before.size, sourceSha256: hash.digest("hex"), directoryMode: await mode(directory),
    fileMode: await mode(store.path), archiveMode: await mode(archive), lockMode: await mode(lock),
    lockHex: (await readFile(lock)).toString("hex"),
  };
  await writeFile(output("checkpoint.json"), JSON.stringify(evidence) + "\n");
  await writeFile(output("checkpoint.jsonl"), await readFile(store.path));
}

async function repair(): Promise<void> {
  let n = 0;
  const store = new WorkerCoordinationStore(join(root, "repair"), { now: () => stamp, idFactory: () => id(++n) });
  await store.append({});
  await appendFile(store.path, Buffer.concat([Buffer.from('{"schemaVersion":1,"x":"'), Buffer.from([0xf0, 0x90])]));
  await store.load(); // Ignores uncommitted bytes. The TS append itself does not call repairTail.
  const fold = new ValidatedJournal(store.path, {
    initial: () => ({}), fold: (_s: object, line: string) => { JSON.parse(line); },
  });
  await withJournalExclusivity(store.path, async () => {
    const { snapshot } = await fold.readSnapshot(() => null);
    await fold.repairTail(snapshot);
  });
  await store.append({});
  await writeFile(output("checkpoint-repair.jsonl"), await readFile(store.path));
}

try {
  await checkpoint();
  await repair();
} finally {
  await rm(root, { recursive: true, force: true });
}
