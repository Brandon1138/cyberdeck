import { spawn, type ChildProcess } from "node:child_process";
import { setMaxListeners } from "node:events";
import { access, constants } from "node:fs/promises";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import type { Launch } from "./fixture.js";
import { unsupported } from "./metrics.js";
import { openClient, Rejected } from "./wire.js";
import { measure, type Settings } from "./workload.js";

// HOME changes the state directory but NOT the uid socket. Only the spawned process
// loads the built entry point. argv[1] must be the socket, never main.js (auto-start).
const bootstrap = [
  'process.title = "cyberdeck-broker";',
  'const {runBroker} = await import(process.argv[2]);',
  'await runBroker(process.argv[1]);',
].join(" ");

export interface Broker { impl: "ts" | "rust"; entry: string }

export function command({ impl, entry }: Broker, socket = "<HOME>/broker.sock") {
  return impl === "ts"
    ? [process.execPath, "--optimize-for-size", "--input-type=module", "--eval", bootstrap, socket, pathToFileURL(entry).href]
    : [entry, "--socket", socket];
}

export async function preflight({ impl, entry }: Broker) {
  try {
    await access(entry, impl === "ts" ? constants.R_OK : constants.X_OK);
  } catch (error) {
    const hint = impl === "ts" ? "Build dist with ./node_modules/.bin/tsc -p tsconfig.json in the isolated worktree."
      : "Pass --broker-cmd pointing at the built Rust executable with private socket support.";
    throw new Error(String(error) + ". " + hint);
  }
}

/** Startup on a large fixture can exceed three minutes on a loaded host; BENCH_READY_TIMEOUT_MS overrides. */
function readyTimeoutMs(): number {
  const raw = Number(process.env.BENCH_READY_TIMEOUT_MS);
  return Number.isInteger(raw) && raw > 0 ? raw : 180_000;
}

async function readiness(launch: Launch, pid: number, start: number, abort: AbortSignal) {
  const deadline = start + readyTimeoutMs();
  let first = Infinity;
  // Independent probes share the same spawn clock. A normal CLI client can also
  // win the race to be the first observed successful status response.
  async function poll(interval: number) {
    let last: unknown;
    while (performance.now() < deadline) {
      abort.throwIfAborted();
      try {
        const client = await openClient(launch.socket, abort, Math.min(5000, deadline - performance.now()));
        try {
          const status = await client.request("broker.status", {}, deadline - performance.now());
          const ms = performance.now() - start;
          if (!status || typeof status !== "object" || !("healthy" in status) || status.healthy !== true
              || !("pid" in status) || status.pid !== pid) {
            throw new Error("Expected healthy broker.status for owned PID " + pid + ", got "
              + String(JSON.stringify(status)).slice(0, 400));
          }
          first = Math.min(first, ms);
          return ms;
        } finally { client.close(); }
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code;
        if (code !== "ENOENT" && code !== "ECONNREFUSED") throw error;
        last = error;
      }
      await sleep(interval, undefined, { signal: abort });
    }
    throw new Error("broker.status readiness timeout after " + readyTimeoutMs() + " ms. Check private socket support. Last error: " + String(last));
  }
  const [cliReadyMs] = await Promise.all([poll(50), poll(5)]);
  return { firstStatusMs: first, cliReadyMs };
}

async function stop(child: ChildProcess, finished: Promise<void>) {
  if (child.pid === undefined || child.exitCode !== null || child.signalCode !== null) return;
  child.kill("SIGTERM");
  const timer = setTimeout(() => {
    if (child.exitCode === null && child.signalCode === null) {
      console.error("Owned broker PID", child.pid, "still running after SIGTERM, sending SIGKILL");
      child.kill("SIGKILL");
    }
  }, 5000);
  try { await finished; } finally { clearTimeout(timer); }
}

export async function launchBroker(broker: Broker, launch: Launch, settings: Settings, threads: number, signal: AbortSignal) {
  signal.throwIfAborted();
  const [executable, ...args] = command(broker, launch.socket);
  const controller = new AbortController();
  const abort = AbortSignal.any([controller.signal, signal]);
  setMaxListeners(settings.loadClients + 8, abort);
  let log = "", exit = "", stage = "spawn";
  const start = performance.now();
  const child = spawn(executable!, args, { env: launch.env, stdio: ["ignore", "pipe", "pipe"] });
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", chunk => { log = (log + chunk).slice(-4096); });
  }
  const finished = new Promise<void>(resolve => {
    child.once("error", error => {
      exit = error.message;
      controller.abort(error);
      if (!child.pid) resolve();
    });
    child.once("exit", (code, sig) => {
      exit = sig ?? "exit code " + code;
      controller.abort(new Error("Broker exited: " + exit));
      resolve();
    });
  });
  try {
    const pid = child.pid;
    if (pid === undefined) {
      await finished;
      throw new Error("Could not start " + executable);
    }
    stage = "startup";
    console.error("Waiting for", broker.impl, "PID", pid, "at", launch.socket);
    const startup = await readiness(launch, pid, start, abort);
    stage = "measurement";
    const run = await measure(launch.socket, launch.home, pid, settings, threads, abort);
    abort.throwIfAborted();
    return { startup, ...run };
  } catch (error) {
    if (stage === "startup" && error instanceof Rejected) {
      const reason = unsupported("broker.status rejected: " + error.message);
      return { startup: reason, idle: reason, latency: reason, load: reason, loadMethods: [],
        postLoad: reason, writes: reason, ptyIngest: reason };
    }
    throw new Error([
      broker.impl + " " + stage + " failed (" + broker.entry + ", PID " + child.pid + ", " + launch.socket + ")",
      String(error), exit, log.trim() && "Broker output (tail):\n" + log.trim(),
    ].filter(Boolean).join("\n"), { cause: error });
  } finally {
    controller.abort();
    await stop(child, finished);
  }
}
