import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { differences } from "./diff.js";
import { digest } from "./digest.js";
import { withSeed } from "./fixtures.js";
import { Normalizer } from "./normalize.js";
import { converse } from "./process.js";
import { cutPoint, recover } from "./crash.js";
import { fixtures, scenarios, send } from "./scenario.js";
export { scenarios, send };

async function main() {
  const { values } = parseArgs({ options: {
    impl: { type: "string" }, mode: { type: "string" }, phase: { type: "string" },
    point: { type: "string" }, bytes: { type: "string" }, verify: { type: "boolean" },
    "broker-cmd": { type: "string" }, scenario: { type: "string" }, "dry-run": { type: "boolean" },
  } });
  const impl = z.enum(["ts", "rust"]).parse(values.impl);
  const mode = z.enum(["record", "compare", "crash"]).parse(values.mode);
  const cut = mode === "crash" ? cutPoint(values.point, values.bytes) : undefined;
  if (!cut && (values.point || values.bytes || values.verify)) throw new Error("Crash options require --mode crash");
  const phase = Number(z.enum(["1", "2", "3"]).parse(values.phase ?? (cut ? "2" : "1")));
  const record = mode === "record" || (cut && impl === "ts" && !values.verify);
  const directory = cut ? join(fixtures, "crash", cut.point + ("bytes" in cut ? "-" + cut.bytes : ""))
    : join(fixtures, "golden");
  if (mode === "record" && impl !== "ts") throw new Error("Only the TypeScript oracle may record");
  let failed = 0;
  for (const { name, spec } of await scenarios(phase, values.scenario, !!cut)) {
    const path = join(directory, name + ".json");
    try {
      const expected = !record && !values["dry-run"]
        ? JSON.parse(await readFile(path, "utf8")) : undefined;
      const actual = await withSeed(spec.seed, async box => {
        const normalize = new Normalizer(box.home, spec, box.seedTimes);
        const wire = values["dry-run"] ? undefined
          : cut ? await recover(box, impl, values["broker-cmd"], spec, cut)
          : await converse(box, impl, values["broker-cmd"], client => send(client, spec, mode === "record"));
        const transcript = normalize.transcript(wire);
        return { version: 1, scenario: spec, transcript, state: await digest(box.state, normalize, spec.phase === 2) };
      });
      if (values["dry-run"]) {
        console.log(name, spec.seed, spec.requests.length, "steps, seed digest", JSON.stringify(actual.state.files));
        continue;
      }
      if (record) {
        await mkdir(directory, { recursive: true });
        const tmp = path + "." + process.pid + ".tmp";
        // Keep large session arrays compact. Never rewrite substrings inside a response.
        const lines = Object.entries(actual).map(([k, v]) => "  " + JSON.stringify(k) + ": " + JSON.stringify(v));
        await writeFile(tmp, "{\n" + lines.join(",\n") + "\n}\n", { flag: "wx" });
        await rename(tmp, path);
      } else {
        const delta = differences(expected, actual);
        if (delta.length) throw new Error(delta.join("\n"));
      }
      console.log(mode, impl, name, record ? "recorded" : "matched", "OK");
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
