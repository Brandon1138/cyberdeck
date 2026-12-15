import { execFileSync } from "node:child_process";
import { access, constants, lstat, writeFile } from "node:fs/promises";
import { arch, cpus, platform, release, totalmem } from "node:os";
import { dirname, resolve } from "node:path";
import { parseArgs } from "node:util";
import { withFixture } from "./bench-broker-port/fixture.js";
import { command, launchBroker, preflight, type Broker } from "./bench-broker-port/launch.js";
import { harnessVersion, normalize, type Report } from "./bench-broker-port/report.js";
import { mix, postLoadSeconds, reads, writeMethod } from "./bench-broker-port/workload.js";

function options() {
  const { values } = parseArgs({ options: {
    impl: { type: "string", default: "ts" },
    "broker-cmd": { type: "string" },
    fixture: { type: "string", default: "default" },
    "idle-seconds": { type: "string", default: "120" },
    "latency-calls": { type: "string", default: "200" },
    "load-clients": { type: "string", default: "16" },
    "load-seconds": { type: "string", default: "30" },
    out: { type: "string" },
    "dry-run": { type: "boolean" },
  } });
  function count(key: keyof typeof values) {
    const n = Number(values[key]);
    if (!Number.isSafeInteger(n) || n <= 0) throw new Error("--" + key + " must be a positive integer");
    return n;
  }
  const { impl, fixture } = values;
  if (impl !== "ts" && impl !== "rust") throw new Error("--impl must be ts or rust");
  if (fixture !== "small" && fixture !== "default") throw new Error("--fixture must be small or default");
  const entry = values["broker-cmd"] ?? (impl === "ts" ? "dist/src/broker/main.js" : "native/target/release/cyberdeck-broker");
  if (!entry.trim()) throw new Error("--broker-cmd requires an entry path");
  const broker: Broker = { impl, entry: resolve(entry) };
  const settings = { idleSeconds: count("idle-seconds"), latencyCalls: count("latency-calls"),
    loadClients: count("load-clients"), loadSeconds: count("load-seconds") };
  return { broker, fixture, settings, dryRun: values["dry-run"], out: values.out } as const;
}

function metadata() {
  const read = (file: string, ...args: string[]) =>
    execFileSync(file, args, { encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "pipe"] }).trim();
  let rustc;
  try { rustc = read("rustc", "--version"); } catch { rustc = "unavailable"; }
  return {
    git: { head: read("git", "rev-parse", "HEAD"), dirty: read("git", "status", "--porcelain").length > 0 },
    host: { os: platform() + " " + release(), arch: arch(), cpus: cpus().length, cpuModel: cpus()[0]?.model,
      memGiB: totalmem() / 1024 ** 3, node: process.version, rustc },
  };
}

// Fail before a multi-minute run. Exclusive creation below also protects against races.
async function checkOutput(file: string) {
  const path = resolve(file);
  if (await lstat(path).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== "ENOENT") throw error;
    return undefined;
  })) throw new Error("--out already exists: " + path);
  await access(dirname(path), constants.W_OK);
}

async function main() {
  const { broker, fixture, settings, dryRun, out } = options();
  const controller = new AbortController();
  const cancel = () => controller.abort(new Error("Benchmark interrupted"));
  process.on("SIGINT", cancel);
  process.on("SIGTERM", cancel);
  try {
    if (!dryRun) {
      if (out !== undefined) await checkOutput(out);
      await preflight(broker);
    }
    const result = await withFixture(fixture, async (launch, inventory) => {
      controller.signal.throwIfAborted();
      const plan = {
        harnessVersion, impl: broker.impl, brokerCmd: command(broker), fixture: inventory, settings,
        workload: { latency: Object.keys(reads(launch.home)), latencyUnit: "ms", loadCandidates: mix,
          postLoadSeconds, writeMethod, writeCalls: settings.latencyCalls },
      };
      if (dryRun) return { dryRun, ...plan, state: launch.state, socket: launch.socket };
      const machine = metadata();
      const run = await launchBroker(broker, launch, settings, inventory.shape.threads, controller.signal);
      const report: Report = { ...plan, ...machine, runs: [run], medians: normalize([run]) };
      return report;
    });
    controller.signal.throwIfAborted();
    const json = JSON.stringify(result, null, 2) + "\n";
    if (out === undefined || dryRun) process.stdout.write(json);
    else {
      await writeFile(out, json, { mode: 0o600, flag: "wx" });
      console.error("Wrote", resolve(out));
    }
  } finally {
    process.off("SIGINT", cancel);
    process.off("SIGTERM", cancel);
  }
}

try { await main(); }
catch (error) {
  console.error("bench-broker-port:", error instanceof Error ? error.message : String(error));
  process.exitCode = 1;
}
