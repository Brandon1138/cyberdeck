import { isDeepStrictEqual } from "node:util";
import { median, unsupported, type Unsupported } from "./metrics.js";

export const harnessVersion = 1;
export type Group = { [name: string]: Group | number | Unsupported };

interface Run extends Record<string, unknown> {
  loadMethods: string[];
}

export interface Report {
  harnessVersion: number;
  impl: string;
  brokerCmd: string[];
  git: { head: string; dirty: boolean };
  host: object;
  fixture: object;
  settings: object;
  workload?: object;
  runs: Run[];
  medians: Group;
}

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

// A missing measurement must never shrink the denominator of a three-run median.
export function normalize(runs: Record<string, unknown>[]): Group {
  if (!runs.length) throw new Error("No benchmark runs");
  const entries = [];
  for (const key of new Set(runs.flatMap(run => Object.keys(run)))) {
    if (key === "loadMethods") continue;
    const values = runs.map(run => run[key]);
    const reasons = values.flatMap(value => {
      if (value === undefined) return ["missing measurement"];
      return record(value) && typeof value.unsupported === "string" ? [value.unsupported] : [];
    });
    if (reasons.length) entries.push([key, unsupported([...new Set(reasons)].join(", "))]);
    else if (values.every((v): v is number => typeof v === "number")) entries.push([key, median(values)]);
    else if (values.every(record)) entries.push([key, normalize(values)]);
    else throw new Error("Invalid metric " + key);
  }
  return Object.fromEntries(entries);
}

function check(report: Report) {
  if (report?.harnessVersion !== harnessVersion || !Array.isArray(report.runs) || !report.runs.length
    || !record(report.fixture) || !record(report.settings) || !record(report.host)
    || !report.runs.every(run => Array.isArray(run.loadMethods) && record(run.startup))) {
    throw new Error("Expected a completed broker benchmark report (version " + harnessVersion + ")");
  }
  if (!report.runs.every(run => isDeepStrictEqual(run.loadMethods, report.runs[0]!.loadMethods))) {
    throw new Error("Inconsistent load methods across runs");
  }
}

function same(a: Report, b: Report, keys: (keyof Report)[]) {
  for (const key of keys) {
    if (!isDeepStrictEqual(a[key], b[key])) throw new Error("Incompatible benchmark " + key);
  }
}

export function merge(reports: Report[]): Report {
  const first = reports[0];
  if (!first) throw new Error("Supply one or more reports to --merge");
  for (const report of reports) {
    check(report);
    same(first, report, ["impl", "brokerCmd", "git", "host", "fixture", "settings", "workload"]);
  }
  const runs = reports.flatMap(report => report.runs);
  const merged = { ...first, runs, medians: normalize(runs) };
  check(merged);
  return merged;
}

function cell(value: unknown): string {
  if (typeof value === "number") return String(Number(value.toPrecision(6)));
  if (record(value) && typeof value.unsupported === "string") {
    return "unsupported (" + value.unsupported.replace(/\|/gu, "\\|").replace(/\s+/gu, " ") + ")";
  }
  return "—";
}

export function compare(before: Report, after: Report) {
  check(before);
  check(after);
  same(before, after, ["fixture", "settings", "workload"]);
  const differentMix = !isDeepStrictEqual(before.runs[0]!.loadMethods, after.runs[0]!.loadMethods);
  const lines = [];
  if (!isDeepStrictEqual(before.host, after.host)) lines.push("**Warning** Host metadata differs.", "");
  if (before.runs.length !== after.runs.length) lines.push("**Warning** Run counts differ.", "");
  if (differentMix) lines.push("**Different load methods** Load and post-load deltas omitted.", "");
  lines.push("| Metric | Before | After | Delta % |", "| --- | ---: | ---: | ---: |");

  function rows(path: string, a: unknown, b: unknown) {
    const left = record(a) && !("unsupported" in a) ? a : undefined;
    const right = record(b) && !("unsupported" in b) ? b : undefined;
    if (left || right) {
      for (const key of new Set([...Object.keys(left ?? {}), ...Object.keys(right ?? {})])) {
        rows(path ? path + "." + key : key, left ? left[key] : a, right ? right[key] : b);
      }
      return;
    }
    const blocked = differentMix && /^(load|postLoad)\./u.test(path);
    let delta = "—";
    if (!blocked && typeof a === "number" && typeof b === "number" && a !== 0) {
      const percent = (b - a) * 100 / Math.abs(a);
      delta = (percent > 0 ? "+" : "") + percent.toFixed(2) + "%";
    }
    const label = path.startsWith("latency.") ? path + " (ms)" : path;
    lines.push("| " + [label, cell(a), cell(b), delta].join(" | ") + " |");
  }
  rows("", normalize(before.runs), normalize(after.runs));
  return lines.join("\n");
}
