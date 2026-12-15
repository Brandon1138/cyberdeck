import { execFile } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify } from "node:util";

export type Unsupported = { unsupported: string };
export function unsupported(reason: unknown): Unsupported {
  return { unsupported: reason instanceof Error ? reason.message : String(reason) };
}

function sorted(values: readonly number[]) {
  if (!values.length || !values.every(Number.isFinite)) throw new Error("Expected finite, non-empty samples");
  return [...values].sort((a, b) => a - b);
}

function rank(values: number[], p: number) {
  return values[Math.ceil(values.length * p / 100) - 1]!;
}

function middle(values: number[]) {
  const i = Math.floor(values.length / 2);
  return values.length % 2 ? values[i]! : (values[i - 1]! + values[i]!) / 2;
}

export function median(values: readonly number[]) {
  return middle(sorted(values));
}

export function latencyMs(samples: readonly number[]) {
  const values = sorted(samples);
  return { p50: rank(values, 50), p95: rank(values, 95), p99: rank(values, 99), max: values.at(-1)! };
}

function distribution(samples: number[]) {
  const values = sorted(samples);
  return { min: values[0]!, median: middle(values), p95: rank(values, 95), max: values.at(-1)! };
}

export interface Sample { ms: number; rssKiB: number; cpuPercent: number }

export function slope(samples: Sample[]) {
  const n = samples.length;
  const t = samples.reduce((sum, s) => sum + s.ms, 0) / n;
  const y = samples.reduce((sum, s) => sum + s.rssKiB, 0) / n;
  const variance = samples.reduce((sum, s) => sum + (s.ms - t) ** 2, 0);
  if (!variance) throw new Error("RSS slope needs two distinct timestamps");
  const covariance = samples.reduce((sum, s) => sum + (s.ms - t) * (s.rssKiB - y), 0);
  return 60_000 * covariance / variance;
}

// One ps snapshot avoids mixing generations between descendant discovery and measurement.
export function processTree(output: string, root: number) {
  const children = new Map<number, number[]>();
  const stats = new Map<number, { rss: number; cpu: number }>();
  for (const line of output.trim().split("\n")) {
    const [pid, parent, rss, cpu] = line.trim().split(/\s+/).map(Number);
    if (pid === undefined || parent === undefined || rss === undefined || cpu === undefined
        || ![pid, parent, rss, cpu].every(Number.isFinite)) throw new Error("Unexpected ps row: " + line);
    stats.set(pid, { rss, cpu });
    const list = children.get(parent) ?? [];
    list.push(pid);
    children.set(parent, list);
  }
  if (!stats.has(root)) throw new Error("Broker PID " + root + " missing from ps");
  let rssKiB = 0, cpuPercent = 0;
  const tree = new Set([root]);
  for (const pid of tree) {
    rssKiB += stats.get(pid)!.rss;
    cpuPercent += stats.get(pid)!.cpu;
    for (const child of children.get(pid) ?? []) tree.add(child);
  }
  return { rssKiB, cpuPercent };
}

export async function sample(pid: number) {
  const { stdout } = await promisify(execFile)("/bin/ps", ["-axo", "pid=,ppid=,rss=,%cpu="], {
    env: { LC_ALL: "C" }, timeout: 5000, maxBuffer: 8 * 1024 ** 2,
  });
  return processTree(stdout, pid);
}

export async function idle(pid: number, seconds: number, signal: AbortSignal) {
  const start = performance.now(), samples: Sample[] = [];
  for (let i = 0; i <= seconds; i++) {
    await sleep(Math.max(0, start + i * 1000 - performance.now()), undefined, { signal });
    const reading = await sample(pid);
    samples.push({ ms: performance.now() - start, ...reading });
  }
  return {
    samples: samples.length,
    rssKiB: distribution(samples.map(s => s.rssKiB)),
    cpuPercent: distribution(samples.map(s => s.cpuPercent)),
    rssKiBPerMin: slope(samples),
  };
}
