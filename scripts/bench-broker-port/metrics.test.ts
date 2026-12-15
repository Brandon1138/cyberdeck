import { describe, expect, it } from "vitest";
import { latencyMs, median, processTree, slope, unsupported } from "./metrics.js";
import { compare, harnessVersion, merge, normalize, type Report } from "./report.js";

describe("process and latency statistics", () => {
  it("uses nearest ranks for tails and arithmetic middle for medians", () => {
    const values = Array.from({ length: 200 }, (_, i) => 200 - i);
    expect(latencyMs(values)).toEqual({ p50: 100, p95: 190, p99: 198, max: 200 });
    expect(values[0]).toBe(200);
    expect(median(values)).toBe(100.5);
    expect(latencyMs([0])).toEqual({ p50: 0, p95: 0, p99: 0, max: 0 });
    expect(() => median([])).toThrow();
    expect(() => latencyMs([1, NaN])).toThrow();
  });

  it("fits all points against actual sample time and scales to KiB per minute", () => {
    const samples = [0, 1000, 3000, 10_000].map(ms => ({ ms: ms + 200, rssKiB: 500 - ms / 1000, cpuPercent: 0 }));
    expect(slope(samples)).toBeCloseTo(-60);
    samples[1]!.rssKiB += 10;
    expect(slope(samples)).toBeCloseTo(-60 * (1 + 25 / 61));
    expect(() => slope(samples.slice(1, 2))).toThrow();
  });

  it("sums descendants from unsorted ps rows while excluding driver, siblings and other trees", () => {
    const ps = " 9 7 11 0.1\n 4 1 800 2.3\n 6 4 1000 5.0\n 7 6 200 4.5\n 8 4 3000 100.0\n 10 6 300 2";
    expect(processTree(ps, 6)).toEqual({ rssKiB: 1511, cpuPercent: 11.6 });
    expect(() => processTree(ps, 100)).toThrow(/missing/u);
    expect(() => processTree("6 4 1000 ?", 6)).toThrow(/ps row/u);
  });
});

function report(ms: number, mix = ["broker.status"]): Report {
  const runs = [{ startup: { cliReadyMs: ms }, latency: { "broker.status": { p95: ms } },
    loadMethods: mix, load: { callsPerSec: ms }, postLoad: { rssKiB: ms },
    writes: unsupported("METHOD_NOT_FOUND | unavailable\nhere") }];
  return { harnessVersion, impl: "ts", brokerCmd: ["node"], fixture: { bytes: 42 },
    host: { os: "test" }, git: { head: "abc", dirty: false }, settings: {}, runs, medians: normalize(runs) };
}

describe("reports", () => {
  it("normalizes nested metrics with dotted methods and retains partial failures", () => {
    expect(normalize([{ x: 10, y: 1, z: 2 }, { x: 20, y: unsupported("missing") }])).toEqual({
      x: 15, y: unsupported("missing"), z: unsupported("missing measurement"),
    });
    const combined = merge([report(200), report(2), report(3)]);
    expect(combined.runs.length).toBe(3);
    expect(combined.medians.latency).toEqual({ "broker.status": { p95: 3 } });
    expect(combined.medians).not.toHaveProperty("loadMethods");
  });

  it("rejects different fixture metadata, settings, and mixed batches", () => {
    const a = report(1);
    expect(() => compare(a, { ...a, fixture: { bytes: 43 } })).toThrow(/fixture/u);
    expect(() => compare(a, { ...a, settings: { loadClients: 2 } })).toThrow(/settings/u);
    expect(() => merge([a, { ...a, impl: "rust" }])).toThrow(/impl/u);
    expect(() => merge([a, report(1, ["thread.list"])])).toThrow(/load methods/u);
    expect(() => compare(a, { ...a, runs: [] })).toThrow(/completed/u);
  });

  it("prints signed changes from unrounded numbers, escapes errors and guards zero baselines", () => {
    const text = compare(report(4), report(3));
    expect(text).toContain("| latency.broker.status.p95 (ms) | 4 | 3 | -25.00% |");
    expect(text).toContain("METHOD_NOT_FOUND \\| unavailable here");
    expect(compare(report(1), report(2))).toContain("+100.00%");
    expect(compare(report(0), report(3))).toContain("| startup.cliReadyMs | 0 | 3 | — |");
  });

  it("shows unsupported sections against individual metrics and withholds mismatched load deltas", () => {
    const after = report(5, ["thread.list"]);
    after.runs[0]!.latency = { "broker.status": unsupported("not ported") };
    const text = compare(report(1), after);
    expect(text).toContain("| latency.broker.status.p95 (ms) | 1 | unsupported (not ported) | — |");
    expect(text).toContain("| load.callsPerSec | 1 | 5 | — |");
    expect(text).toContain("| postLoad.rssKiB | 1 | 5 | — |");
    expect(text).toContain("| startup.cliReadyMs | 1 | 5 | +400.00% |");
  });
});
