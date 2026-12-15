import { constants } from "node:fs";
import { lstat, open } from "node:fs/promises";
import { dirname, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import type { Sandbox } from "./fixtures.js";
import { converse } from "./process.js";
import { checkResponse, journals, type Scenario } from "./scenario.js";
import type { Wire } from "./wire.js";

export function cutPoint(point = "torn", bytes?: string) {
  if (point === "sent" || point === "committed") {
    if (bytes !== undefined) throw new Error("--bytes requires torn or append");
    return { point } as const;
  }
  if (point !== "append" && point !== "torn") throw new Error("Expected sent, append, committed or torn");
  const count = bytes ?? "4";
  if (!/^[1-9]\d*$/.test(count) || !Number.isSafeInteger(Number(count))) throw new Error("Invalid --bytes");
  return { point, bytes: Number(count) } as const;
}
type Cut = ReturnType<typeof cutPoint>;

export function tornLength(before: number, after: number, keep: number) {
  if (![before, after, keep].every(Number.isSafeInteger) || before < 0 || keep < 1 || keep >= after - before) {
    throw new Error("Expected a partial append, before=" + before + " after=" + after + " keep=" + keep);
  }
  return before + keep;
}

// The scenario supplies no filesystem paths. Each allowlisted journal is one
// directory under state. Never truncate a symlink, hard link or an old row.
async function size(path: string) {
  try {
    if (!(await lstat(dirname(dirname(path)))).isDirectory() || !(await lstat(dirname(path))).isDirectory()) throw new Error("Invalid journal directory");
    const stat = await lstat(path);
    if (!stat.isFile() || stat.nlink !== 1) throw new Error("Expected private regular file " + path);
    return stat.size;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return 0;
    throw error;
  }
}

export async function tear(path: string, before: number, keep: number) {
  const end = tornLength(before, await size(path), keep);
  const handle = await open(path, constants.O_RDWR | constants.O_NOFOLLOW);
  try {
    const stat = await handle.stat();
    if (stat.nlink !== 1 || !stat.isFile() || stat.size <= end + 1) throw new Error("Expected incomplete JSON");
    const bytes = Buffer.alloc(stat.size - before);
    if ((await handle.read(bytes, 0, bytes.length, before)).bytesRead !== bytes.length
      || bytes.indexOf(10) !== bytes.length - 1) throw new Error("Expected exactly one complete JSONL append");
    JSON.parse(bytes.toString("utf8"));
    await handle.truncate(end);
    await handle.sync();
  } finally { await handle.close(); }
}

async function interrupt(client: Wire, kill: () => void, step: Scenario["requests"][number],
  path: string, before: number, cut: Cut) {
  if (cut.point === "sent") {
    // Successful completion of the stream write, without waiting for a response.
    await new Promise<void>((resolve, reject) => {
      void client.request(step.method, step.params, 30_000, () => {
        try { kill(); resolve(); } catch (error) { reject(error); }
      }).catch(reject);
    });
    return;
  }
  const reply = client.request(step.method, step.params).then(frame => {
    checkResponse(step, frame);
    return frame;
  });
  if (cut.point === "append") {
    let failure: unknown;
    void reply.catch(error => { failure = error; });
    const deadline = Date.now() + 30_000;
    while ((await size(path)) - before < cut.bytes) {
      if (failure) throw failure;
      if (Date.now() >= deadline) throw new Error("Journal growth threshold not reached " + path);
      await sleep(1);
    }
    if (failure) throw failure;
  } else {
    const frame = await reply;
    kill();
    return frame;
  }
  kill();
}

export async function recover(box: Sandbox, impl: "ts" | "rust", entry: string | undefined, spec: Scenario, cut: Cut, launch: typeof converse = converse) {
  const write = spec.requests[0]!, read = spec.requests[1]!;
  const [journal] = journals[write.method as keyof typeof journals];
  const path = join(box.state, journal);
  const { before, acknowledgement } = await launch(box, impl, entry, async (client, kill) => {
    const baseline = await size(path);
    const reply = await interrupt(client, kill, write, path, baseline, cut);
    return { before: baseline, acknowledgement: reply };
  });
  // converse has reaped the exact PID with SIGKILL. Preserve even the stale
  // socket for the implementation's own restart logic.
  if (cut.point === "torn") await tear(path, before, cut.bytes);
  if (cut.point === "committed" && await size(path) <= before) throw new Error("No acknowledged append " + journal);
  return launch(box, impl, entry, async client => {
    const frame = await client.request(read.method, read.params);
    // Only an acknowledged, intact append must satisfy the normal post-write
    // assertion. For other cuts the recovered TS observation is the oracle.
    if (cut.point === "committed") {
      if (!acknowledgement) throw new Error("Missing committed acknowledgement");
      checkResponse(read, frame);
      if (write.method === "agent.workflow.create") {
        const id = (acknowledgement.result as { id: string }).id;
        if (!Array.isArray(frame.result) || frame.result[0]?.id !== id) {
          throw new Error("Recovered workflow does not match acknowledged ID " + id);
        }
      }
      return { journal, cut, responses: [acknowledgement, frame], pushes: client.pushes };
    }
    // The write may have been lost. Validate any returned rows without
    // imposing the post-write expectations on this recovery.
    checkResponse({ method: read.method, params: read.params, concurrency: 1 }, frame);
    return { journal, cut, responses: [frame], pushes: client.pushes };
  });
}
