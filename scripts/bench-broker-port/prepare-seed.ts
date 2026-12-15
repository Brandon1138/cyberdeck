// Build a steady-state benchmark seed: generate a fixture, let the TS broker run its
// first-start migrations on it once (timed — that is the "first start" metric), shut it
// down cleanly, and keep the migrated HOME. bench-broker-port.ts then copies this seed for
// every run when BENCH_SEED_DIR points at it, so TS and Rust start from identical,
// already-migrated state — what a broker sees on an ordinary restart.
//
//   node --import tsx scripts/bench-broker-port/prepare-seed.ts --fixture default --out <dir>
import { spawn } from "node:child_process";
import { mkdir, writeFile, access } from "node:fs/promises";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";
import { generate } from "../bench-state-fixtures.js";
import { paths, shapes } from "./fixture.js";
import { command } from "./launch.js";
import { openClient } from "./wire.js";

const { values } = parseArgs({ options: {
  fixture: { type: "string", default: "default" },
  out: { type: "string" },
  entry: { type: "string", default: "dist/src/broker/main.js" },
  "timeout-minutes": { type: "string", default: "90" },
} });
const name = values.fixture as keyof typeof shapes;
if (!shapes[name]) throw new Error("--fixture must be small or default");
if (!values.out) throw new Error("--out <dir> is required");
const out = resolve(values.out);
try { await access(out); throw new Error(out + " already exists"); } catch (error) {
  if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
}
const launch = paths(join(out, "home"));
await mkdir(launch.state, { recursive: true, mode: 0o700 });
const genStart = performance.now();
const journals = await generate(launch.state, shapes[name]);
const generateMs = performance.now() - genStart;

const [executable, ...args] = command({ impl: "ts", entry: resolve(values.entry) }, launch.socket);
const start = performance.now();
const child = spawn(executable!, args, { env: launch.env, stdio: ["ignore", "inherit", "inherit"] });
let exited = false;
child.once("exit", () => { exited = true; });
const deadline = start + Number(values["timeout-minutes"]) * 60_000;
const abort = new AbortController();
let readyMs: number | undefined;
while (performance.now() < deadline && !exited) {
  try {
    const client = await openClient(launch.socket, abort.signal, 1000);
    await client.request("broker.status", {}, 60_000);
    readyMs = performance.now() - start;
    await client.request("broker.shutdown", {}, 60_000).catch(() => undefined);
    client.close();
    break;
  } catch { await sleep(1000); }
}
if (readyMs === undefined) { child.kill("SIGTERM"); throw new Error("TS broker never became ready"); }
while (!exited) await sleep(250);
await writeFile(join(out, "journals.json"), JSON.stringify(journals, null, 2) + "\n");
await writeFile(join(out, "first-start.json"), JSON.stringify({
  fixture: name, shape: shapes[name], generateMs, tsFirstStartReadyMs: readyMs,
  note: "TS first start on freshly generated (legacy-shaped) state, including its migrations",
}, null, 2) + "\n");
console.log(JSON.stringify({ out, generateMs, tsFirstStartReadyMs: readyMs }));
