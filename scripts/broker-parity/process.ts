import { spawn } from "node:child_process";
import { once } from "node:events";
import { lstat } from "node:fs/promises";
import { connect } from "node:net";
import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import type { Sandbox } from "./fixtures.js";
import { Wire } from "./wire.js";

export const repo = fileURLToPath(new URL("../../", import.meta.url));

export function command(impl: "ts" | "rust", entry: string | undefined, socket: string) {
  if (entry && !entry.endsWith(".js") && !entry.endsWith(".ts") && !entry.endsWith(".mjs")) {
    return { file: resolve(entry), args: ["--socket", socket] };
  }
  if (impl === "rust") throw new Error("--impl rust requires --broker-cmd <executable supporting --socket PATH>");
  const main = entry ? resolve(entry) : resolve(repo, "src/broker/main.ts");
  if (!main.match(/\/broker\/main\.[jt]s$/)) {
    // Custom JS fixture brokers have the same external interface as native executables.
    return { file: process.execPath, args: [...main.endsWith(".ts") ? ["--import", "tsx"] : [], main, "--socket", socket] };
  }
  return { file: process.execPath, args: ["--optimize-for-size", ...main.endsWith(".ts") ? ["--import", "tsx"] : [],
    "--import", new URL("./private-socket.mjs", import.meta.url).href, main] };
}

async function ready(socket: string, pid: number, done: () => boolean) {
  const end = Date.now() + 180_000;
  while (Date.now() < end) {
    if (done()) throw new Error("Broker exited before readiness");
    try {
      const info = await lstat(socket);
      if (!info.isSocket()) throw new Error("Not a socket " + socket);
      if ((info.mode & 0o777) !== 0o600) {
        // Allow listen -> chmod to finish.
        await sleep(50);
        if (((await lstat(socket)).mode & 0o777) !== 0o600) throw new Error("Broker socket must be 0600");
      }
      const io = connect(socket);
      const client = new Wire(io);
      try {
        await once(io, "connect", { signal: AbortSignal.timeout(5_000) });
        const response = await client.request("broker.status", {}, 5_000);
        const status = response.result as { healthy?: boolean; pid?: number } | undefined;
        if (!response.ok || status?.healthy !== true || status.pid !== pid) {
          throw new Error("Expected healthy owned PID " + pid + ", got " + JSON.stringify(response));
        }
        return client;
      } catch (error) { client.close(); throw error; }
    } catch (error) {
      if (!["ENOENT", "ECONNREFUSED"].includes((error as NodeJS.ErrnoException).code ?? "")) throw error;
      await sleep(50);
    }
  }
  throw new Error("Timed out waiting 180s for private socket " + socket + " (expected --socket PATH support)");
}

export async function converse<T>(box: Sandbox, impl: "ts" | "rust", entry: string | undefined,
  work: (client: Wire, crash: () => void) => Promise<T>): Promise<T> {
  const { file, args } = command(impl, entry, box.socket);
  const child = spawn(file, args, { cwd: repo, env: box.env, stdio: ["ignore", "pipe", "pipe"] });
  let log = "";
  const record = (data: Buffer) => { log = (log + data.toString()).slice(-4000); };
  child.stderr.on("data", record);
  child.stdout.on("data", record);
  let stopped = false, killed = false;
  const exit = new Promise<string>(resolveExit => {
    child.once("error", err => { stopped = true; resolveExit(err.message); });
    child.once("exit", (code, signal) => { stopped = true; resolveExit(signal ?? String(code)); });
  });
  let client: Wire | undefined;
  let failure: unknown;
  let result: T;
  try {
    if (!child.pid) throw new Error("Cannot spawn " + file);
    client = await ready(box.socket, child.pid, () => stopped);
    result = await work(client, () => {
      if (stopped || killed || !child.kill("SIGKILL")) throw new Error("Could not kill owned child");
      killed = true;
    });
    if (!killed) {
      client.check();
      if (stopped) throw new Error("Unexpected broker exit");
    }
  } catch (error) { failure = error; }
  finally {
    client?.close();
    // Never use a pid returned over the wire or a global broker control command.
    if (!stopped && !killed && child.pid) child.kill("SIGTERM");
    const timer = setTimeout(() => { if (!stopped) child.kill("SIGKILL"); }, 15_000);
    const status = await exit;
    clearTimeout(timer);
    if (failure || status !== (killed ? "SIGKILL" : "0")) {
      throw new Error([failure, file + " exit=" + status, log.trim()].filter(Boolean).join("\n"));
    }
  }
  return result!;
}
