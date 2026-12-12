import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { TelemetryBudget } from "../../src/observability/telemetry-budget.js";

vi.mock("node:fs", async (importOriginal) => {
  const fs = await importOriginal<typeof import("node:fs")>();
  return { ...fs, writeFileSync: vi.fn(fs.writeFileSync) };
});

const roots: string[] = [];
function fixture() {
  const root = mkdtempSync(join(tmpdir(), "telemetry-budget-"));
  roots.push(root);
  return join(root, "budget.json");
}
afterEach(() => {
  vi.mocked(writeFileSync).mockReset();
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

it("enforces explicit caps and consistent run sampling without an invented free-tier allowance", () => {
  let now = 0; const budget = new TelemetryBudget(2, 1, () => now);
  expect([budget.admit("run"), budget.admit("run"), budget.admit("run")]).toEqual([true, true, false]);
  now = 86400000; expect(budget.admit("run")).toBe(true);
  expect(new TelemetryBudget(0, 1).admit("run")).toBe(false);
  const sampled = new TelemetryBudget(100, 0.1);
  expect(sampled.admit("same")).toBe(sampled.admit("same"));
});

it("restores anonymous debits, IDs and the exact cap across restarts without writing on rejection", () => {
  const path = fixture();
  const open = () => new TelemetryBudget(4, 1, () => 0, path);
  const first = open();
  expect(first.admit("run")).toBe(true);
  expect(first.admit("run", "a\nb")).toBe(true);
  expect(first.admit("run")).toBe(true);
  const next = open();
  expect(next.admit("run", "a\nb")).toBe(false);
  expect(next.health()).toMatchObject({ used: 3, dropped: 0 });
  expect(next.admit("run", "last")).toBe(true);
  const full = open();
  expect(full.admit("run", "extra")).toBe(false);
  expect(full.health()).toMatchObject({ used: 4, dropped: 1 });
  expect(writeFileSync).toHaveBeenCalledTimes(4);
});

it("upgrades an existing snapshot by appending and remembers its anonymous usage", () => {
  const path = fixture();
  const legacy = JSON.stringify({ day: "1970-01-01", used: 2, seen: ["old"] });
  writeFileSync(path, legacy, { mode: 0o600 });
  const open = () => new TelemetryBudget(3, 1, () => 0, path);
  const budget = open();
  expect(budget.admit("run", "old")).toBe(false);
  expect(budget.admit("run", "new")).toBe(true);
  expect(readFileSync(path, "utf8").startsWith(legacy)).toBe(true);
  expect(open().admit("run", "extra")).toBe(false);
});

it("replaces yesterday's ledger on the first accepted event after UTC midnight", () => {
  const path = fixture();
  let time = Date.parse("2026-12-12T23:59:59.999Z");
  const open = () => new TelemetryBudget(2, 1, () => time, path);
  const budget = open();
  expect(budget.admit("run", "repeat")).toBe(true);
  expect(budget.admit("run", "yesterday")).toBe(true);
  const previous = readFileSync(path, "utf8");
  time++;
  expect(new TelemetryBudget(2, 0, () => time, path).admit("run", "skip")).toBe(false);
  expect(readFileSync(path, "utf8")).toBe(previous);
  expect(budget.admit("run", "repeat")).toBe(true);
  expect(readFileSync(path, "utf8")).not.toContain("yesterday");
  const next = open();
  expect(next.health()).toMatchObject({ day: "2026-12-13", used: 1 });
  expect(next.admit("run", "repeat")).toBe(false);
  expect(next.admit("run", "yesterday")).toBe(true);
  expect(open().admit("run", "over")).toBe(false);
});

it("writes one bounded record per UUID, independent of the number already admitted", () => {
  const path = fixture();
  const budget = new TelemetryBudget(128, 1, () => 0, path);
  for (let i = 0; i < 128; i++) {
    expect(budget.admit("run", `00000000-0000-4000-8000-${String(i).padStart(12, "0")}`)).toBe(true);
  }
  const sizes = vi.mocked(writeFileSync).mock.calls.map(([, body]) => Buffer.byteLength(String(body)));
  expect(sizes).toEqual([78, ...Array(127).fill(39)]);
  expect(statSync(path).size).toBe(78 + 127 * 39);
  expect(statSync(path).mode & 0o777).toBe(0o600);
});

it("throws on write failure and refuses to append beyond an uncertain tail", () => {
  const path = fixture();
  const budget = new TelemetryBudget(4, 1, () => 0, path);
  expect(budget.admit("run", "one")).toBe(true);
  vi.mocked(writeFileSync).mockImplementationOnce(() => { throw new Error("ENOSPC"); });
  expect(() => budget.admit("run", "two")).toThrow("ENOSPC");
  expect(() => budget.admit("run", "three")).toThrow("TELEMETRY_BUDGET_WRITE_FAILED");
  writeFileSync(path, '"part', { flag: "a" });
  expect(() => new TelemetryBudget(4, 1, () => 0, path)).toThrow("TELEMETRY_BUDGET_TRUNCATED");
});

it("keeps the previous ledger if rollover fails before rename", () => {
  const path = fixture();
  let time = 0;
  const open = () => new TelemetryBudget(1, 1, () => time, path);
  const budget = open();
  expect(budget.admit("run", "old")).toBe(true);
  const previous = readFileSync(path, "utf8");
  time = 86400000;
  vi.mocked(writeFileSync).mockImplementationOnce(() => { throw new Error("ENOSPC"); });
  expect(() => budget.admit("run", "new")).toThrow("ENOSPC");
  expect(readFileSync(path, "utf8")).toBe(previous);
  expect(open().admit("run", "new")).toBe(true);
  expect(open().admit("run", "extra")).toBe(false);
});

it("refuses to create an append-only suffix if the ledger disappears", () => {
  const path = fixture();
  const budget = new TelemetryBudget(3, 1, () => 0, path);
  expect(budget.admit("run", "one")).toBe(true);
  rmSync(path);
  expect(() => budget.admit("run", "two")).toThrow("ENOENT");
  expect(() => readFileSync(path)).toThrow("ENOENT");
});
