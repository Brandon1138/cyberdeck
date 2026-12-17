// Use the same TS oracle data and checks as run.ts. Only the transport changes.
// The Rust unit test runs Startup and MethodRegistry without opening a socket.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { withSeed } from "../../../../../scripts/broker-parity/fixtures.js";
import { differences } from "../../../../../scripts/broker-parity/diff.js";
import { digest } from "../../../../../scripts/broker-parity/digest.js";
import { Normalizer } from "../../../../../scripts/broker-parity/normalize.js";
import { fixtures, scenarios, send } from "../../../../../scripts/broker-parity/scenario.js";
import type { Wire, Response } from "../../../../../scripts/broker-parity/wire.js";

const input = createInterface({ input: process.stdin });
const lines = input[Symbol.asyncIterator]();
async function receive() {
  const reply = await lines.next();
  if (reply.done) throw Error("Dispatch ended early");
  return JSON.parse(reply.value);
}

try {
  const [scenario] = await scenarios(2, process.argv[2]);
  if (!scenario) throw Error("Expected a broker parity scenario");
  const { name, spec } = scenario;
  const expected = JSON.parse(await readFile(join(fixtures, "golden", name + ".json"), "utf8"));
  await withSeed(spec.seed, async box => {
    const normalize = new Normalizer(box.home, spec, box.seedTimes);
    if (process.platform === "linux") {
      // The goldens were recorded on macOS. Artifact descriptors store absolute
      // paths under the platform state root (XDG on Linux), which is the only
      // platform difference in their bytes. Compare under the recorded root.
      const disk = normalize.disk.bind(normalize);
      normalize.disk = (text: string) =>
        disk(text).replaceAll("<home>/.local/state/cyberdeck/", "<home>/Library/Application Support/Cyberdeck/");
    }
    console.log(JSON.stringify({ state: box.state, socket: box.socket }));
    let id = 0;
    const client = {
      pushes: [] as unknown[],
      async request(method: string, params: unknown): Promise<Response> {
        const requestId = ++id;
        console.log(JSON.stringify({ id: requestId, method, params }));
        const { frame, pushes } = await receive();
        if (frame.id !== requestId) throw Error("Mismatched response id");
        this.pushes.push(...pushes);
        return frame;
      },
    };
    await client.request("broker.status", {});
    const wire = await send(client as Wire, spec, false);
    console.log("null");
    if (await receive() !== "closed") throw Error("Expected orderly shutdown");
    const transcript = normalize.transcript(wire);
    const actual = { version: 1, scenario: spec, transcript, state: await digest(box.state, normalize, spec.phase === 2) };
    const delta = differences(expected, actual);
    if (delta.length) throw Error(name + "\n" + delta.join("\n"));
  });
} finally {
  input.close();
}
