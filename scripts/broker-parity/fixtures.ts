import { appendFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { generate, id, at, type Shape } from "../bench-state-fixtures.js";

const shapes: Record<"small" | "big", Shape> = {
  small: { threads: 6, snapshots: 10, coordinationMiB: 0.015625, instructions: 6, bindings: 2 },
  // Keep the 25 MiB catalog and trigger startup compaction, but keep the rebuilt
  // activity feed below rotation. Sealed hashes commit to raw observation times.
  big: { threads: 128, snapshots: 1024, coordinationMiB: 1, instructions: 1000, bindings: 500 },
};
export type Seed = keyof typeof shapes | "archive" | "empty";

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
  const shape = shapes[seed === "archive" ? "small" : seed];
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

  if (seed !== "archive") return;
  // Only terminal or completed records. Nothing in a read fixture may dispatch work.
  const jobId = id(1, 13), correlationId = id(2, 13);
  const result = { outcome: "completed", summary: "Offline report", artifacts: [] };
  await write("control-plane/jobs.jsonl", [{
    schemaVersion: 1, recordType: "job.snapshot", eventId: id(3, 13), persistedAt: at,
    state: {
      record: { schemaVersion: 1, id: jobId, correlationId, createdAt: at, updatedAt: at,
        request: { schemaVersion: 1, provider: "codex", cwd: "/fixture/project",
          sandbox: "read-only", instruction: "Summarize synthetic work" },
        lifecycle: { status: "settled", finishedAt: at, result } },
      idempotencyKey: "archive-job", parentSessionId: id(0),
      reportBack: { schemaVersion: 1, jobId, correlationId, parentSessionId: id(0), result,
        state: "delivered", attempts: 1, createdAt: at, updatedAt: at, deliveredAt: at },
    },
  }]);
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

export interface Sandbox { home: string; state: string; socket: string; env: NodeJS.ProcessEnv }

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
    return await work({ home, state, socket, env });
  } finally { await rm(home, { recursive: true, force: true }); }
}
