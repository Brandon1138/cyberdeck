import { appendFile, readFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { createHash } from "node:crypto";
import { generate, id, at, resident, instruction, renewal, type Shape } from "../bench-state-fixtures.js";

const sha256 = (value: string) => createHash("sha256").update(value).digest("hex");
const shapes: Record<"small" | "big", Shape> = {
  small: { threads: 6, snapshots: 10, coordinationMiB: 0.015625, instructions: 6, bindings: 2 },
  // Keep the 25 MiB catalog and trigger startup compaction, but keep the rebuilt
  // activity feed below rotation. Sealed hashes commit to raw observation times.
  big: { threads: 128, snapshots: 1024, coordinationMiB: 1, instructions: 1000, bindings: 500 },
};
export type Seed = keyof typeof shapes | "archive" | "empty" | "jobs" | "leases" | "mailbox" | "resident" | "catalog" | "reserved" | "renewal";
export const reservation = { id: id(1, 18), expectedIncarnation: 0, reason: "passive-start", phase: "launching",
  successor: { sessionId: id(99), incarnation: 1, generation: 1 }, attempts: 1 };

function residentRecord(revision: number, mutationId: string, state: object) {
  return { revision, mutationId, requestHash: sha256(JSON.stringify({ expected: revision - 1, next: state })), state };
}

async function seedState(root: string, seed: Seed) {
  const write = async (path: string, rows: unknown[]) => {
    await mkdir(dirname(join(root, path)), { recursive: true, mode: 0o700 });
    await writeFile(join(root, path), rows.map(row => JSON.stringify(row) + "\n").join(""), { flag: "wx", mode: 0o600 });
  };
  // Avoid a host git discovery pass even if /fixture/project happens to exist.
  await write("ui/fleet-preferences.jsonl", [
    { recordType: "fleet.project-migration", eventId: id(1, 8), persistedAt: at, key: "/@project-migration" },
    ...seed === "empty" ? [] : [
      { recordType: "fleet.project", eventId: id(2, 8), persistedAt: at, root: "/fixture/project", registered: true },
      { recordType: "fleet.nvim-layout", eventId: id(3, 8), persistedAt: at, key: "/@nvim-layout", enabled: false },
    ],
  ]);
  if (seed === "empty") return;
  const shape = shapes[seed === "big" ? "big" : "small"];
  await generate(root, shape);

  // The benchmark catalog has an exited primary. Seed its already-observed disconnect
  // so recovery cannot manufacture a moving grace deadline or a fresh liveness receipt.
  const controllerId = "orchestrator:fleet";
  await appendFile(join(root, "orchestration/worker-coordination-v1.jsonl"), JSON.stringify({
    schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(0, 9), persistedAt: at,
    subjects: [], events: [], checkpoints: [], audits: [], receipts: [], handoffs: [],
    liveness: [{ controller: { controllerId, familyId: controllerId, scope: { kind: "fleet", scopeId: "fleet" } },
      state: "disconnected", session: { sessionId: id(0), generation: 1 }, observedAt: at, reason: "fixture" }],
  }) + "\n");
  // Include nonempty ordered pages, and pre-seed the terminal catch-up dedupe keys.
  await write("orchestration/orchestrator-notifications-v1.jsonl",
    Array.from({ length: shape.threads - 2 }, (_, index) => {
      const sessionId = id(index + 2);
      return { schemaVersion: 1, recordId: id(index, 10), persistedAt: at, recordType: "orchestrator-notification.append",
        notification: { id: id(index, 11), cursor: index + 1, controllerId, kind: "settled", severity: "info",
          sessionId, workerId: sessionId, taskId: sessionId, summary: "Synthetic settlement " + index, refs: [],
          wakeEligible: false, createdAt: at, deliveredVia: [], schemaVersion: 1, dedupeKey: "settled:" + sessionId + ":terminal" } };
    }));
  await write("threads/semantic-transcript.jsonl", [1, 2, 3].map(cursor => ({
    id: id(cursor, 12), cursor, sessionId: id(cursor === 2 ? 3 : 2), occurredAt: at, kind: "lifecycle",
    source: "broker", text: "Synthetic observation " + cursor, data: {},
  })));

  if (seed === "catalog") {
    // Skip the benchmark padding in full-session responses and crash goldens.
    const path = join(root, "sessions/catalog.jsonl");
    const rows = (await readFile(path, "utf8")).trimEnd().split("\n").map(line => {
      const row = JSON.parse(line);
      delete row.record.providerInstructions;
      delete row.record.launchRecord;
      return JSON.stringify(row);
    });
    await writeFile(path, rows.join("\n") + "\n");
  }
  if (seed === "mailbox") {
    await write("ui/fleet-detaches.jsonl", [{ recordType: "fleet.detach", eventId: id(1, 16), persistedAt: at,
      identity: "operator:parity", sessionId: id(99) }]);
    await appendFile(join(root, "orchestration/instructions.jsonl"),
      JSON.stringify({ ...instruction(8, 4), status: "queued",
        submissionAttempt: { targetSessionId: id(2), actorSessionId: id(0), generation: 1, at, outcome: "refused" } }) + "\n");
  }
  if (seed === "leases") {
    // A disconnected owner inside its grace period. A fixed future stamp keeps the
    // grant usable without a running actor, wall-clock-derived seed or heartbeat.
    const observedAt = "2099-01-01T00:00:00.000Z";
    const original = renewal(0, 4).subjects![0]!;
    const leaseToken = sha256("parity only, synthetic receipt").slice(0, 43);
    const lease = { ...original.lease, expiresAt: observedAt, tokenHash: sha256(leaseToken) };
    const mutationId = "parity-acquired";
    await appendFile(join(root, "orchestration/worker-coordination-v1.jsonl"), JSON.stringify({
      schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(2, 16), persistedAt: at,
      subjects: [{ ...original, lifecycle: "done", lease }], events: [], checkpoints: [], audits: [],
      liveness: [{ controller: lease.controller, state: "disconnected", session: { sessionId: id(0), generation: 1 },
        observedAt, reason: "synthetic grace period" }], handoffs: [],
      receipts: [{ mutationId, operation: "acquire", recordedAt: at,
        result: { mutationId, operation: "acquire", idempotentReplay: false,
          outcomes: [{ subjectId: id(2), code: "ACQUIRED", leaseVersion: 1, leaseToken,
            currentController: lease.controller, leaseExpiresAt: observedAt }] } }],
    }) + "\n");
  }
  if (seed === "reserved") {
    // An assigned but absent successor must remain unresolved on resume.
    // The existing reservation prevents a duplicate provider launch.
    const state = { schemaVersion: 1, revision: 1, desired: "suspended",
      selection: { provider: "codex", model: "synthetic", cwd: "/fixture/project" }, incarnation: 0,
      transition: reservation,
      retainedSessionIds: [id(99)], updatedAt: at };
    await write("orchestration/strigoi/records.jsonl", [residentRecord(1, "parity-reserved", state)]);
  }
  if (seed === "resident" || seed === "renewal") {
    // A held identity and an immutable zero-source packet. Recovery adoption is
    // allowed while regular admission is frozen. No provider may be launched.
    const artifactId = id(1, 17), coverageId = id(2, 17);
    const body = JSON.stringify({ schemaVersion: 2, author: { sessionId: id(1), incarnation: 1, generation: 1 },
      createdAt: at, prose: "Synthetic checkpoint", coverageId, sourceCount: 0 });
    const hash = sha256(body), path = join(root, "artifacts/sha256", hash);
    await mkdir(dirname(path), { recursive: true, mode: 0o700 });
    await writeFile(path, body, { flag: "wx", mode: 0o600 });
    const mediaType = "application/json";
    await write("artifacts/metadata/" + artifactId + ".json", [{ schemaVersion: 1, logicalKind: "strigoi-packet",
      descriptor: { schemaVersion: 1, id: artifactId, name: "strigoi-packet.json", mediaType, byteLength: Buffer.byteLength(body),
        digest: "sha256:" + hash, content: { kind: "file", path, mediaType }, createdAt: at } }]);
    const state = { schemaVersion: 1, revision: 1, desired: "enabled",
      selection: { provider: "codex", model: "synthetic", cwd: "/fixture/project" },
      activeGeneration: 1, activeBinding: resident, incarnation: 1, latestPacket: { artifactId, sha256: hash, coverageId },
      retainedSessionIds: [id(1)], hold: { code: "continuity-evidence-unavailable", detail: "Synthetic hold", sourceIds: [] },
      updatedAt: at };
    const records = [residentRecord(1, "parity-activation", state)];
    if (seed === "renewal") {
      // Retry an earlier request after suspension. No new succession can run.
      const { hold, retainedSessionIds, latestPacket, updatedAt, ...active } = state;
      const transition = { id: id(2, 18), expectedIncarnation: 1, reason: "operator-request", phase: "requested",
        predecessor: { sessionId: id(1), incarnation: 1, generation: 1 }, attempts: 0, requestedAt: at,
        phaseTimes: { requested: at }, recovery: true, lastMutationId: "renew:parity-repeat" };
      const next = { ...active, revision: 2, transition, latestPacket, retainedSessionIds,
        successionRequests: [{ mutationId: "parity-repeat", expectedIncarnation: 1, reason: transition.reason, transitionId: transition.id }],
        successionHistory: [], updatedAt };
      records.push(residentRecord(2, transition.lastMutationId, next),
        residentRecord(3, "parity-pause", { ...next, revision: 3, desired: "suspended" }));
    }
    await write("orchestration/strigoi/records.jsonl", records);
  }
  if (seed !== "archive" && seed !== "jobs") return;
  // Neither interrupted nor settled jobs can dispatch work.
  const jobId = id(1, 13), correlationId = id(2, 13);
  const result = { outcome: "completed", summary: "Offline report", artifacts: [] };
  await write("control-plane/jobs.jsonl", [{
    schemaVersion: 1, recordType: "job.snapshot", eventId: id(3, 13), persistedAt: at,
    state: {
      record: { schemaVersion: 1, id: jobId, correlationId, createdAt: at, updatedAt: at,
        request: { schemaVersion: 1, provider: "codex", cwd: "/fixture/project",
          sandbox: "read-only", instruction: "Summarize synthetic work" },
        lifecycle: seed === "jobs" ? { status: "interrupted", interruptedAt: at, reason: "Offline" }
          : { status: "settled", finishedAt: at, result } },
      idempotencyKey: "archive-job", parentSessionId: id(0),
      reportBack: seed === "jobs" ? undefined : { schemaVersion: 1, jobId, correlationId, parentSessionId: id(0), result,
        state: "delivered", attempts: 1, createdAt: at, updatedAt: at, deliveredAt: at },
    },
  }]);
  if (seed === "jobs") return;
  const runId = id(1, 14);
  await write("orchestration/workflow-runs.jsonl", [{
    id: runId, ownerSessionId: id(0), name: "Synthetic run", participantSessionIds: [id(0), id(2)],
    status: "completed", limits: { maxMessages: 100, maxTurns: 20, maxHops: 8 },
    messageCount: 2, turnCount: 2, createdAt: at, updatedAt: at,
  }]);
  await write("orchestration/workflow-messages.jsonl", [1, 2].map(cursor => ({
    id: id(cursor + 1, 14), cursor, runId, messageId: id(cursor + 3, 14),
    fromSessionId: id(cursor === 1 ? 0 : 2), toSessionId: id(cursor === 1 ? 2 : 0),
    text: "Synthetic message " + cursor, wake: false, hop: 0, createdAt: at,
  })));
  const dropBoxPath = join(root, "scouts", id(5));
  const evidencePath = join(dropBoxPath, "evidence.md");
  await mkdir(dropBoxPath, { recursive: true, mode: 0o700 });
  await writeFile(evidencePath, "0123456789abcdef".repeat(16) + "\nSecond page — 雪\n", { flag: "wx", mode: 0o600 });
  await appendFile(join(root, "sessions/catalog.jsonl"), JSON.stringify({
    schemaVersion: 2, recordType: "session.snapshot", eventId: id(1, 15), persistedAt: at,
    snapshot: { id: id(5), provider: "cursor", kind: "worker", profile: "scout", name: "Archived Scout",
      generation: 1, cwd: "/fixture/project", sandbox: "read-only", createdAt: at, updatedAt: at,
      executionState: "exited", detached: true, attachmentState: "detached", attentionState: "done",
      pid: 0, exitCode: 0, childIds: [], pinned: true,
      scout: { dropBoxPath, reportPath: join(dropBoxPath, "card.md"), evidencePath,
        canary: { status: "pending" }, reportState: "missing", terminalState: "budget_exhausted" } },
  }) + "\n");
}

export interface Sandbox { home: string; state: string; socket: string; env: NodeJS.ProcessEnv; seedTimes: Set<string> }

export async function withSeed<T>(seed: Seed, work: (sandbox: Sandbox) => Promise<T>): Promise<T> {
  const home = await mkdtemp("/tmp/cd-parity-");
  try {
    const xdg = join(home, ".local/state");
    const state = process.platform === "linux" ? join(xdg, "cyberdeck") : join(home, "Library/Application Support/Cyberdeck");
    const socket = join(home, "broker.sock");
    const env = {
      HOME: home, TMPDIR: home, XDG_STATE_HOME: xdg, PATH: "/usr/bin:/bin", LC_ALL: "C",
      TSX_DISABLE_CACHE: "1", CYBERDECK_BROKER_SOCKET: socket,
    };
    await mkdir(state, { recursive: true, mode: 0o700 });
    await seedState(state, seed);
    // All fixture clocks are 'at' except for the coordination history and
    // synthetic lease grace period. Read their exact values before any writes.
    const seedTimes = new Set([at]);
    if (seed !== "empty") {
      const history = await readFile(join(state, "orchestration/worker-coordination-v1.jsonl"), "utf8");
      for (const time of history.match(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/g) ?? []) seedTimes.add(time);
    }
    return await work({ home, state, socket, env, seedTimes });
  } finally { await rm(home, { recursive: true, force: true }); }
}
