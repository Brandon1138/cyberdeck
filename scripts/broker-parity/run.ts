import { mkdir, readFile, readdir, rename, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { differences } from "./diff.js";
import { digest } from "./digest.js";
import { withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { converse, repo } from "./process.js";
import type { Response, Wire } from "./wire.js";

const fixtures = join(repo, "test/fixtures/broker-parity");
const scenarioSchema = z.object({
  phase: z.union([z.literal(1), z.literal(2), z.literal(3)]),
  seed: z.enum(["empty", "small", "big", "archive"]),
  requests: z.array(z.object({
    method: z.string().min(1), params: z.unknown(),
    concurrency: z.number().int().min(1).max(64).default(1),
    error: z.string().optional(),
  }).strict()).min(1),
}).strict();
type Scenario = z.output<typeof scenarioSchema>;

export async function scenarios(phase: number, only?: string) {
  const cases: { name: string; spec: Scenario }[] = [];
  const dir = join(fixtures, "scenarios");
  for (const file of (await readdir(dir)).sort()) {
    if (!/^[a-z0-9-]+\.json$/.test(file)) continue;
    const name = file.slice(0, -5);
    if (only && only !== name) continue;
    const spec = scenarioSchema.parse(JSON.parse(await readFile(join(dir, file), "utf8")));
    if (spec.phase <= phase) cases.push({ name, spec });
  }
  if (!cases.length) throw new Error("No matching scenarios for phase " + phase + " " + (only ?? ""));
  return cases;
}

export async function send(client: Wire, spec: Scenario, recording: boolean) {
  const responses: Response[] = [];
  for (const { method, params, concurrency, error } of spec.requests) {
    let payload = params;
    if (method === "fleet.snapshot" && params && typeof params === "object"
      && "version" in params && params.version === "$previous.version") {
      const prior = responses.at(-1)?.result;
      if (prior && typeof prior === "object" && "version" in prior && typeof prior.version === "string") {
        payload = { ...params, version: prior.version };
      } else if (recording) {
        throw new Error("fleet.snapshot missing previous version " + JSON.stringify(responses.at(-1)).slice(0, 300));
      }
      // On comparison the literal marker is a stale base. Continue so the structural
      // diff exposes the original missing version, other frames and final state.
    }
    const group = await Promise.all(Array.from({ length: concurrency }, () => client.request(method, payload)));
    for (const frame of group) {
      // A broken fixture must never silently become an all-error golden.
      if (recording && (error === undefined ? !frame.ok : frame.ok || frame.error?.code !== error)) {
        throw new Error(method + " expected " + (error ?? "success") + ", got " + JSON.stringify(frame).slice(0, 500));
      }
      responses.push(frame);
    }
  }
  return { responses, pushes: client.pushes };
}

async function main() {
  const { values } = parseArgs({ options: {
    impl: { type: "string" }, mode: { type: "string" }, phase: { type: "string", default: "1" },
    "broker-cmd": { type: "string" }, scenario: { type: "string" }, "dry-run": { type: "boolean" },
  } });
  const impl = z.enum(["ts", "rust"]).parse(values.impl);
  const mode = z.enum(["record", "compare"]).parse(values.mode);
  const phase = Number(z.enum(["1", "2", "3"]).parse(values.phase));
  if (mode === "record" && impl !== "ts") throw new Error("Only the TypeScript oracle may record");
  let failed = 0;
  for (const { name, spec } of await scenarios(phase, values.scenario)) {
    const path = join(fixtures, "golden", name + ".json");
    try {
      const expected = mode === "compare" && !values["dry-run"]
        ? JSON.parse(await readFile(path, "utf8")) : undefined;
      const actual = await withSeed(spec.seed, async box => {
        const normalize = new Normalizer(box.home);
        const wire = values["dry-run"] ? undefined
          : await converse(box, impl, values["broker-cmd"], client => send(client, spec, mode === "record"));
        const transcript = normalize.value(wire);
        return { version: 1, scenario: spec, transcript, state: await digest(box.state, normalize) };
      });
      if (values["dry-run"]) {
        console.log(name, spec.seed, spec.requests.length, "steps, seed digest", JSON.stringify(actual.state.files));
        continue;
      }
      if (mode === "record") {
        await mkdir(join(fixtures, "golden"), { recursive: true });
        const tmp = path + "." + process.pid + ".tmp";
        // Keep large session arrays compact. Never rewrite substrings inside a response.
        const lines = Object.entries(actual).map(([k, v]) => "  " + JSON.stringify(k) + ": " + JSON.stringify(v));
        await writeFile(tmp, "{\n" + lines.join(",\n") + "\n}\n", { flag: "wx" });
        await rename(tmp, path);
      } else {
        const delta = differences(expected, actual);
        if (delta.length) throw new Error(delta.join("\n"));
      }
      console.log(mode, impl, name, "OK");
    } catch (error) {
      failed++;
      console.error(name + " FAILED\n" + (error instanceof Error ? error.message : String(error)));
    }
  }
  if (failed) process.exitCode = 1;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch(error => { console.error(error); process.exitCode = 1; });
}
