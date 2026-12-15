import { readFile, readdir } from "node:fs/promises";
import { setTimeout as sleep } from "node:timers/promises";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { z } from "zod";
import { reservation } from "./fixtures.js";
import { validateRun } from "./proofs.js";
import { repo } from "./process.js";
import type { Response, Wire } from "./wire.js";

export const fixtures = join(repo, "test/fixtures/broker-parity");

// Only known single-journal writes can be interrupted. Recovery reuses the next
// request from the normal visibility check, on an independent connection.
export const journals = {
  "fleet.nvimLayout.set": ["ui/fleet-preferences.jsonl", "fleet.nvimLayout"],
  "session.rename": ["sessions/catalog.jsonl", "session.list"],
  "agent.workflow.create": ["orchestration/workflow-runs.jsonl", "workflow.list"],
  "agent.notifications.configure": ["orchestration/orchestrator-notifications-v1.jsonl", "agent.notifications.read"],
  "orchestrator.peerCreate": ["orchestration/bindings.jsonl", "agent.actor.describe"],
} as const;

function paramObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

const request = z.object({
  method: z.string().min(1), params: z.unknown(),
  concurrency: z.number().int().min(1).max(64).default(1),
  waitForHold: z.literal(true).optional(),
  expectEmpty: z.literal(true).optional(),
  error: z.string().min(1).optional(),
  // Scalar expectations keyed by dotted result paths, including array indexes.
  expect: z.record(z.string(), z.union([z.string(), z.boolean(), z.number(), z.null()])).optional(),
}).strict().refine(r => [r.error, r.expect, r.expectEmpty].filter(Boolean).length <= 1, "Conflicting expectations");

const reference = /^\$result\.(\d+)\.(id|epoch)$/;
export const scenarioSchema = z.object({
  phase: z.union([z.literal(1), z.literal(2), z.literal(3)]),
  seed: z.enum(["empty", "small", "big", "archive", "mailbox", "leases", "jobs", "resident", "catalog", "reserved", "renewal"]),
  requests: z.array(request).min(1),
  crash: z.boolean().optional(),
}).strict().superRefine(({ phase, seed, requests, crash }, ctx) => {
  const fail = (message: string) => ctx.addIssue({ code: "custom", message });
  for (const [i, step] of requests.entries()) {
    if (step.waitForHold && (seed !== "reserved" || step.method !== "strigoi.inspect" || step.error || step.concurrency !== 1
      || i !== requests.length - 1 || !step.expect?.["state.hold.code"])) fail("Hold polling requires a final Strigoi inspection");
    if (!paramObject(step.params)) continue; // Negative wire cases may send any JSON.
    for (const value of Object.values(step.params)) {
      if (typeof value !== "string" || !value.startsWith("$result.")) continue;
      const match = value.match(reference);
      const prior = match && requests[Number(match[1])];
      if (!prior || Number(match[1]) >= i || prior.concurrency !== 1 || prior.error) {
        fail("Invalid or ambiguous result reference " + value);
      }
    }
  }
  if (crash) {
    const [write, read] = requests;
    if (phase !== 2 || !write || !read || write.error || read.error || write.concurrency !== 1 || read.concurrency !== 1
      || !paramObject(write.params) || !paramObject(read.params)
      || !Object.hasOwn(journals, write.method) || journals[write.method as keyof typeof journals][1] !== read.method
      || Object.values(read.params).some(v => typeof v === "string" && v.startsWith("$result."))
      || (read.method === "agent.notifications.read" && Object.keys(read.params).some(k => k !== "actorSessionId"))) {
      fail("Crash requires an isolated phase 2 write and independent read");
    }
  }
});
export type Scenario = z.output<typeof scenarioSchema>;

export async function scenarios(phase: number, only?: string, crash = false) {
  const cases: { name: string; spec: Scenario }[] = [];
  const dir = join(fixtures, "scenarios");
  for (const file of (await readdir(dir)).sort()) {
    if (!/^[a-z0-9-]+\.json$/.test(file)) continue;
    const name = file.slice(0, -5);
    if (only && only !== name) continue;
    const spec = scenarioSchema.parse(JSON.parse(await readFile(join(dir, file), "utf8")));
    if (spec.phase <= phase && (!crash || spec.crash)) cases.push({ name, spec });
  }
  if (!cases.length) throw new Error("No matching scenarios for phase " + phase + " " + (only ?? ""));
  return cases;
}

function field(value: unknown, key: string): unknown {
  return value && typeof value === "object" && Object.hasOwn(value, key)
    ? (value as Record<string, unknown>)[key] : undefined;
}

export function checkResponse(step: Scenario["requests"][number], frame: Response) {
  const { method, error, expect } = step;
  if (error === undefined ? !frame.ok : frame.ok || frame.error?.code !== error) {
    throw new Error(method + " expected " + (error ?? "success") + ", got " + JSON.stringify(frame).slice(0, 500));
  }
  if (step.expectEmpty && !isDeepStrictEqual(frame.result, {})) throw new Error(method + " expected an empty object");
  if (frame.ok && method === "agent.worker.wait") checkWait(step.params, field(frame.result, "wait"));
  if (frame.ok && ["agent.workflow.create", "agent.workflow.cancel", "workflow.cancel"].includes(method)) {
    validateRun(frame.result);
  }
  if (frame.ok && (method === "agent.workflow.list" || method === "workflow.list")) {
    if (!Array.isArray(frame.result)) throw new Error("Missing workflow list");
    frame.result.forEach(validateRun);
  }
  for (const [path, expected] of Object.entries(expect ?? {})) {
    const actual = path ? path.split(".").reduce<unknown>(field, frame.result) : frame.result;
    if (actual !== expected) throw new Error(method + " result." + path + " expected " + expected + ", got " + actual);
  }
}

function checkWait(params: unknown, wait: unknown) {
  const timeout = field(params, "timeoutSeconds") ?? 300;
  const seconds = z.int().nonnegative();
  const parsed = z.object({ timeoutSeconds: seconds, elapsedSeconds: seconds,
    remainingSeconds: seconds, segmentSeconds: seconds }).safeParse(wait);
  if (!parsed.success || parsed.data.timeoutSeconds !== timeout) throw new Error("Invalid wait seconds or timeout");
  const { elapsedSeconds: elapsed, remainingSeconds: remaining, segmentSeconds: segment } = parsed.data;
  // Both intervals are rounded independently. At a half second they round up
  // together. Remaining clamps to zero on overrun. Allow one second of
  // rounding slack for the fresh ticket's 250 ms response allowance.
  const total = elapsed + remaining;
  if (remaining > timeout || segment > Math.min(90, timeout) || total < timeout
    || total > timeout + 1
    || (!field(params, "settleOnIntervention") && timeout <= 90 && segment < remaining)) {
    throw new Error("Impossible wait budget " + JSON.stringify(wait));
  }
}

async function inspectHold(client: Wire, step: Scenario["requests"][number], payload: unknown) {
  const deadline = performance.now() + 5_000;
  const timeout = () => {
    const left = Math.ceil(deadline - performance.now());
    if (left <= 0) throw new Error("Strigoi hold timeout");
    return left;
  };
  let firstId: number | undefined;
  for (;;) {
    const frame = await client.request(step.method, payload, timeout());
    timeout();
    firstId ??= frame.id;
    const state = field(frame.result, "state");
    const held = field(state, "hold") !== undefined;
    if (!frame.ok || field(frame.result, "ownership") !== "unknown" || field(frame.result, "readiness") !== "held"
      || field(frame.result, "runtime") !== undefined || field(state, "desired") !== "enabled"
      || field(state, "activeBinding") !== undefined || field(state, "revision") !== (held ? 3 : 2)
      || !isDeepStrictEqual(field(state, "retainedSessionIds"), [reservation.successor.sessionId])
      || !isDeepStrictEqual(field(state, "transition"), { ...reservation, recoveryAttempts: 0 })) {
      throw new Error("Invalid reserved successor inspection " + JSON.stringify(frame));
    }
    // Wire correlates each real ID. Only the number of valid transitions may vary.
    if (held) return { ...frame, id: firstId };
    await sleep(Math.min(25, timeout()));
  }
}

export async function send(client: Wire, spec: Scenario, recording: boolean) {
  const responses: Response[] = [], steps: Response[] = [];
  for (const step of spec.requests) {
    const { method, params, concurrency } = step;
    const payload = !paramObject(params) ? params : Object.fromEntries(Object.entries(params).map(([key, value]) => {
      const match = typeof value === "string" && value.match(reference);
      const version = method === "fleet.snapshot" && key === "version" && value === "$previous.version";
      if (!match && !version) return [key, value];
      const prior = match ? field(steps[Number(match[1])]?.result, match[2]!) : field(steps.at(-1)?.result, "version");
      if (typeof prior === "string") return [key, prior];
      if (recording) throw new Error(method + " missing result for " + value);
      // Keep going during comparison so the diff exposes the original missing result.
      return [key, value];
    }));
    const group = step.waitForHold ? [await inspectHold(client, step, payload)]
      : await Promise.all(Array.from({ length: concurrency }, () => client.request(method, payload)));
    if (recording || spec.phase === 2) for (const frame of group) checkResponse(step, frame);
    responses.push(...group);
    steps.push(group.at(-1)!);
  }
  return { responses, pushes: client.pushes };
}
