import { spawn } from "node:child_process";
import { accessSync, chmodSync, closeSync, constants, existsSync, fchmodSync, fstatSync, mkdirSync, openSync, readFileSync, statSync, writeSync } from "node:fs";
import { basename, dirname, extname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { appStateDirectory, brokerSocketPath } from "../broker/app-paths.js";
import { RpcClient } from "../client/rpc-client.js";

export async function withClient<T>(operation: (client: RpcClient) => Promise<T>): Promise<T> {
  const client = await RpcClient.connect(brokerSocketPath);
  try {
    return await operation(client);
  } finally {
    client.close();
  }
}

export function projectRootFromModulePath(modulePath: string): string {
  // This module compiles to <root>/dist/src/cli/runtime.js and runs from <root>/src/cli/runtime.ts
  // under tsx — one directory deeper than the src/cli.ts entry this logic originally lived in.
  const sourceDirectory = dirname(modulePath);
  const grandparent = dirname(dirname(sourceDirectory));
  const isCompiledLayout = extname(modulePath) === ".js" && basename(grandparent) === "dist";
  return isCompiledLayout ? dirname(grandparent) : grandparent;
}

export function projectRoot(): string {
  return projectRootFromModulePath(fileURLToPath(import.meta.url));
}

export function cliEntrypointFromModulePath(modulePath: string): string {
  return resolve(dirname(dirname(modulePath)), `cli${extname(modulePath)}`);
}

export function cliEntrypoint(): string {
  return resolve(process.argv[1] ?? cliEntrypointFromModulePath(fileURLToPath(import.meta.url)));
}

/**
 * How long a starting broker is given before the wait is called a failure.
 *
 * Startup replays durable state — the coordination log and every activity event — so it is a
 * function of how much history this machine has, not a constant. Five seconds was under that on a
 * real journal, and the message it produced (`connect ENOENT`) described the socket that did not
 * exist yet rather than the broker that was still working, which reads as a broken broker. The wait
 * ends early when the child dies, so a generous limit costs nothing on the failure path.
 */
const BROKER_READY_TIMEOUT_MS = 180_000;

/**
 * Wait for the broker to answer. `abandoned` reports that the process being waited on is gone, so a
 * broker that died is a prompt failure rather than a long silence ending in a timeout.
 */
export async function waitForBroker(
  timeoutMs = BROKER_READY_TIMEOUT_MS,
  abandoned?: () => boolean,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  let lastError: unknown;
  while (Date.now() < deadline) {
    try {
      await withClient((client) => client.request("broker.status", {}));
      return;
    } catch (error) {
      lastError = error;
      if (abandoned?.() === true) throw new Error("Broker exited during startup");
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }
  throw new Error(`Broker readiness timed out after ${timeoutMs}ms. The broker may still be starting; run \`cyberdeck broker status\` before retrying. Last connection error: ${lastError instanceof Error ? lastError.message : String(lastError)}`);
}

export async function waitForBrokerStop(timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      await withClient((client) => client.request("broker.status", {}));
      await new Promise((resolve) => setTimeout(resolve, 50));
    } catch (error) {
      if (isBrokerUnavailable(error)) return;
      throw error;
    }
  }
  throw new Error("Broker did not stop before the restart timeout");
}

type BrokerCommand = { executable: string; args: string[]; implementation: "rust" | "ts"; notice?: string };

/**
 * Rust is the default broker. `CYBERDECK_BROKER_IMPL=rust` makes a missing binary an error,
 * `CYBERDECK_BROKER_IMPL=ts` asks for the TypeScript broker, and otherwise a checkout or package
 * without the binary (the npm package ships none) runs TypeScript and says why.
 */
function brokerCommand(root: string): BrokerCommand {
  const requested = process.env.CYBERDECK_BROKER_IMPL;
  const candidates = [
    resolve(root, "dist", "native", "bin", `${process.platform}-${process.arch}`, "cyberdeck-broker"),
    resolve(root, "native", "target", "release", "cyberdeck-broker"),
  ];
  if (requested !== "ts") {
    for (const executable of candidates) {
      try {
        accessSync(executable, constants.X_OK);
        if (statSync(executable).isFile()) return { executable, args: [], implementation: "rust" };
      } catch {
        // A development checkout may only have the workspace release binary.
      }
    }
    if (requested === "rust") {
      throw new Error(`Rust broker executable is missing or not executable. Checked ${candidates.join(" and ")}. Run \`pnpm build:native\` first.`);
    }
  }
  const brokerEntry = resolve(root, "dist", "src", "broker", "main.js");
  if (!existsSync(brokerEntry)) {
    throw new Error("Built broker is missing; run `pnpm build` first");
  }
  // Keep transient replay allocations from growing the broker heap aggressively.
  const command: BrokerCommand = { executable: process.execPath, args: ["--optimize-for-size", brokerEntry], implementation: "ts" };
  if (requested !== "ts") {
    command.notice = `Rust broker executable not found (checked ${candidates.join(" and ")}); starting the TypeScript broker. Run \`pnpm build:native\` to use Rust.`;
  }
  return command;
}

export async function startDetachedBroker(announce = true): Promise<void> {
  return startBroker(announce);
}

async function startBroker(announce: boolean, prepared?: BrokerCommand): Promise<void> {
  if (existsSync(brokerSocketPath)) {
    try {
      await withClient((client) => client.request("broker.status", {}));
      if (announce) process.stdout.write(`Cyberdeck broker is running at ${brokerSocketPath}\n`);
      return;
    } catch (error) {
      if (!isBrokerUnavailable(error)) throw error;
    }
  }
  const command = prepared ?? brokerCommand(projectRoot());
  mkdirSync(appStateDirectory, { recursive: true, mode: 0o700 });
  chmodSync(appStateDirectory, 0o700);
  const logPath = resolve(appStateDirectory, "broker.log");
  // Repair privacy before a child can write, including failures before broker startup.
  const logDescriptor = openSync(logPath, "a", 0o600);
  // Where this child's output begins, so a failure quotes what it wrote and not the whole history.
  let exitDescription: string | undefined;
  let logStart: number;
  try {
    fchmodSync(logDescriptor, 0o600);
    logStart = fstatSync(logDescriptor).size;
    if (command.notice !== undefined) {
      writeSync(logDescriptor, `${new Date().toISOString()} ${command.notice}\n`);
      if (announce) process.stderr.write(`${command.notice}\n`);
    }
    const child = spawn(command.executable, command.args, {
      cwd: projectRoot(),
      detached: true,
      stdio: ["ignore", logDescriptor, logDescriptor],
    });
    child.once("exit", (code, signal) => {
      exitDescription = signal ?? `exit code ${code}`;
    });
    child.unref();
  } finally {
    closeSync(logDescriptor);
  }
  try {
    await waitForBroker(BROKER_READY_TIMEOUT_MS, () => exitDescription !== undefined);
  } catch (error) {
    // The child's own words, not just the socket that is missing because of them. Without this the
    // caller sees `connect ENOENT` and reads it as a connection problem, while the reason the
    // broker never listened is sitting unread in the log.
    const reported = brokerStartupOutput(logPath, logStart);
    const message = error instanceof Error ? error.message : String(error);
    throw new Error([exitDescription ? `${message} (${exitDescription})` : message, reported].filter(Boolean).join("\n"));
  }
  if (announce) process.stdout.write(`Cyberdeck broker (${command.implementation}) is running at ${brokerSocketPath}\n`);
}

/** What one starting broker wrote to the shared log, bounded so a loop cannot flood the terminal. */
function brokerStartupOutput(logPath: string, from: number): string | undefined {
  let written: string;
  try {
    written = readFileSync(logPath).subarray(from).toString("utf8");
  } catch {
    return undefined;
  }
  const lines = written.split("\n").map((line) => line.trim()).filter((line) => line !== "");
  if (lines.length === 0) return undefined;
  const shown = lines.slice(-10);
  return [`Broker log (${logPath}):`, ...shown.map((line) => `  ${line}`)].join("\n");
}

export function isBrokerUnavailable(error: unknown): boolean {
  if (!(error instanceof Error) || !("code" in error)) return false;
  return error.code === "ENOENT" || error.code === "ECONNREFUSED";
}

export async function restartDetachedBroker(): Promise<void> {
  // Choose before shutdown: a missing required binary must leave a healthy broker and its sessions alone.
  const prepared = brokerCommand(projectRoot());
  try {
    await withClient((client) => client.request("broker.shutdown", {}));
    await waitForBrokerStop();
  } catch (error) {
    if (!isBrokerUnavailable(error)) throw error;
  }
  if (prepared.notice !== undefined) process.stderr.write(`${prepared.notice}\n`);
  await startBroker(false, prepared);
  process.stdout.write(`Cyberdeck broker (${prepared.implementation}) restarted at ${brokerSocketPath}\n`);
}
