import { appendFile, chmod, mkdtemp, readFile, rename, rm, truncate, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import * as privateFiles from "../../src/persistence/private-files.js";
import { ValidatedJournal } from "../../src/persistence/validated-journal.js";

const roots: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  await Promise.all(roots.splice(0).map(path => rm(path, { recursive: true, force: true })));
});

async function fixture(initial = '1\n2\n') {
  const directory = await mkdtemp(join(tmpdir(), "journal-fold-"));
  roots.push(directory);
  const path = join(directory, "records.jsonl");
  await writeFile(path, initial, { mode: 0o600 });
  const visits: number[] = [];
  const journal = new ValidatedJournal<unknown[]>(path, {
    initial: () => [],
    fold(rows, line, lineNumber) {
      visits.push(lineNumber);
      rows.push(JSON.parse(line));
    },
  });
  return { path, journal, visits };
}

it("folds each own line exactly once across individual and batched reads at UTF-8 byte offsets", async () => {
  const long = "x".repeat(65534) + "é";
  const { journal, visits } = await fixture(JSON.stringify(long) + "\n");
  expect(await journal.read()).toEqual([long]);
  for (let i = 0; i < 32; i++) {
    await journal.append({ i, text: "✓" });
    expect(await journal.readSelected(rows => rows.at(-1))).toEqual({ i, text: "✓" });
  }
  const input = { id: "original" };
  const writes = Promise.all([journal.append(input), journal.append(true), journal.append(0)]);
  input.id = "changed";
  await writes;
  const snapshot = await journal.read();
  expect(snapshot.slice(-3)).toEqual([{ id: "original" }, true, 0]);
  (snapshot[33] as typeof input).id = "forged";
  expect(await journal.readSelected(rows => rows[33])).toEqual({ id: "original" });
  expect(visits).toEqual(Array.from({ length: 36 }, (_, i) => i + 1));
});

it("replays from zero for external growth, same-size edits, shrink, replacement and deletion", async () => {
  const { path, journal, visits } = await fixture();
  const full = async (rows: number[]) => {
    visits.length = 0;
    expect(await journal.read()).toEqual(rows);
    expect(visits).toEqual(rows.map((_, i) => i + 1));
  };
  await full([1, 2]);
  await appendFile(path, "3\n");
  await full([1, 2, 3]);
  await writeFile(path, "7\n2\n3\n");
  await full([7, 2, 3]);
  await truncate(path, 4);
  await full([7, 2]);
  await writeFile(path + ".new", "8\n2\n", { mode: 0o600 });
  await rename(path + ".new", path);
  await full([8, 2]);
  await rm(path);
  await full([]);
  await journal.append(4);
  await full([4]);
});

it("discards progress on unexplained timestamp changes before and after append", async () => {
  const { path, journal, visits } = await fixture();
  await journal.read();
  visits.length = 0;
  await utimes(path, 100, 100);
  await journal.append(3);
  expect(await journal.read()).toEqual([1, 2, 3]);
  await journal.append(4);
  await chmod(path, 0o400);
  expect(await journal.read()).toEqual([1, 2, 3, 4]);
  expect(visits).toEqual([1, 2, 3, 1, 2, 3, 4]);
});

it.each(["prefix", "suffix", "growth"] as const)("replays when another writer changes the %s inside writeFile", async damage => {
  const { path, journal, visits } = await fixture();
  await journal.read();
  visits.length = 0;
  const open = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementationOnce(async path => {
    const file = await open(path);
    const write = file.writeFile.bind(file);
    vi.spyOn(file, "writeFile").mockImplementationOnce(async (...args) => {
      if (damage === "prefix") await writeFile(path, "9\n2\n");
      await write(...args);
      if (damage === "suffix") await writeFile(path, "1\n2\n8\n");
      if (damage === "growth") await appendFile(path, "7\n");
    });
    return file;
  });
  await journal.append(3);
  const actual = (await readFile(path, "utf8")).trim().split("\n").map(Number);
  expect(await journal.read()).toEqual(actual);
  expect(visits).toEqual(actual.map((_, i) => i + 1));
});

it.each(["sync", "close"] as const)("drops the candidate after ambiguous %s failure", async failure => {
  const { journal, visits } = await fixture();
  await journal.read();
  const open = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementationOnce(async path => {
    const file = await open(path);
    const close = file.close.bind(file);
    if (failure === "sync") vi.spyOn(file, "sync").mockRejectedValueOnce(new Error("EIO"));
    else vi.spyOn(file, "close").mockImplementationOnce(async () => { await close(); throw new Error("EIO"); });
    return file;
  });
  await expect(journal.append(3)).rejects.toThrow("EIO");
  expect(await journal.read()).toEqual([1, 2, 3]);
  expect(visits).toEqual([1, 2, 1, 2, 3]);
});

it("never folds past a torn boundary or publishes partial state after invalid input", async () => {
  const { path, journal, visits } = await fixture("1\n2");
  expect(await journal.read()).toEqual([1]);
  await journal.append(3);
  expect(await journal.read()).toEqual([1, 23]);
  expect(visits).toEqual([1, 1, 2]);
  await journal.append(4);
  await journal.append(undefined); // legacy wire format produces an invalid committed line
  await expect(journal.read()).rejects.toThrow();
  await expect(journal.read()).rejects.toThrow();
  expect(visits.slice(-6)).toEqual([3, 4, 1, 2, 3, 4]);
  await writeFile(path, "1\n23\n");
  expect(await journal.read()).toEqual([1, 23]);
});

it("aborts atomic tail repair if validated input changed before rewrite", async () => {
  const { path, journal } = await fixture("1\n2");
  const { snapshot } = await journal.readSnapshot(() => undefined);
  expect(snapshot.committedBytes).toBe(2);
  expect(Object.isFrozen(snapshot)).toBe(true);
  await appendFile(path, "\n");
  await expect(journal.repairTail(snapshot)).rejects.toThrow("Journal changed");
  expect(await readFile(path, "utf8")).toBe("1\n2\n");
  expect(await journal.read()).toEqual([1, 2]);
});
