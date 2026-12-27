import { appendFile, lstat, mkdir, mkdtemp, readFile, rename, rm, symlink, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { WorkerCoordinationRuntime } from "../../src/persistence/worker-coordination-runtime.js";
import { withJournalExclusivity } from "../../src/persistence/journal-exclusivity.js";
import type { SessionRecord } from "../../src/domain/session.js";
import { OrchestratorStore } from "../../src/persistence/orchestrator-store.js";
import {
  WorkerCoordinationService,
  type WorkerCoordinationOptions,
} from "../../src/broker/worker-coordination.js";
import {
  WorkerCoordinationStore,
  WorkerCoordinationStoreError,
} from "../../src/persistence/worker-coordination-store.js";

const directories: string[] = [];
const NOW = "2026-07-27T10:00:00.000Z";

afterEach(async () => {
  await Promise.all(directories.splice(0).map((path) => rm(path, { recursive: true, force: true })));
});

async function directory(): Promise<string> {
  const path = await mkdtemp(join(tmpdir(), "cyberdeck-worker-coordination-store-"));
  directories.push(path);
  return path;
}

function coordinationRuntime(options: {
  stateDirectory: string;
  recoveredSessions?: readonly SessionRecord[];
  orchestrators?: OrchestratorStore;
  service?: Omit<WorkerCoordinationOptions, "store">;
}) {
  const { service, ...runtimeOptions } = options;
  return new WorkerCoordinationRuntime({
    ...runtimeOptions,
    createService: (store) => new WorkerCoordinationService({ store, ...service }),
  });
}

function session(overrides: Partial<SessionRecord> = {}): SessionRecord {
  const id = crypto.randomUUID();
  return {
    provider: "codex",
    cwd: "/tmp/repo",
    detached: true,
    sandbox: "read-only",
    kind: "worker",
    id,
    generation: 1,
    createdAt: NOW,
    updatedAt: NOW,
    executionState: "active",
    attachmentState: "detached",
    pid: 123,
    exitCode: null,
    childIds: [],
    attentionState: "working",
    ...overrides,
  };
}

describe("WorkerCoordinationStore and migration", () => {
  it.each(["directory", "selector", "file-link", "dangling", "pending", "guard-link", "missing"])(
    "refuses %s for direct writes, replay and cached evidence", async kind => {
      const root = await directory();
      const store = new WorkerCoordinationStore(root);
      await store.append({});
      await store.readEvidence();
      const guard = join(root, "orchestration", "coordination-sqlite.guard");
      const saved = store.path + ".saved";
      const bytes = await readFile(store.path);
      if (kind !== "pending" && kind !== "guard-link") await rename(store.path, saved);
      switch (kind) {
        case "directory": await mkdir(store.path); break;
        case "selector": await symlink(root, store.path); break;
        case "file-link": await symlink(saved, store.path); break;
        case "dangling": await symlink(saved + ".absent", store.path); break;
        case "guard-link": await symlink(saved, guard); break;
        default: await writeFile(guard, "", { mode: 0o600 });
      }
      const refusal = { code: "SCHEMA_VERSION_UNSUPPORTED" };
      await expect(store.load()).rejects.toMatchObject(refusal);
      await expect(store.readEvidence()).rejects.toMatchObject(refusal);
      await expect(store.readEvidenceFor(new Set(), new Set(), undefined)).rejects.toMatchObject(refusal);
      await expect(store.hasEvidenceOwnership([], "test")).rejects.toMatchObject(refusal);
      await expect(store.append({})).rejects.toMatchObject(refusal);
      expect(await readFile(kind === "pending" || kind === "guard-link" ? store.path : saved)).toEqual(bytes);
      if (kind === "missing") await expect(lstat(store.path)).rejects.toMatchObject({ code: "ENOENT" });
      if (kind === "dangling") await expect(lstat(saved + ".absent")).rejects.toMatchObject({ code: "ENOENT" });
    },
  );

  it("rechecks authority after waiting on migration and resumes only after downgrade", async () => {
    const root = await directory();
    let signal!: () => void;
    const queued = new Promise<void>(resolve => { signal = resolve; });
    const store = new WorkerCoordinationStore(root, { onTiming: ({ stage }) => {
      if (stage === "append-queue") signal();
    } });
    const guard = join(root, "orchestration", "coordination-sqlite.guard");
    let append!: Promise<void>;
    await withJournalExclusivity(store.path, async () => {
      append = store.append({});
      await queued;
      await writeFile(guard, "pending", { mode: 0o600 });
    });
    await expect(append).rejects.toMatchObject({ code: "SCHEMA_VERSION_UNSUPPORTED" });
    await expect(lstat(store.path)).rejects.toMatchObject({ code: "ENOENT" });
    await unlink(guard);
    await store.append({});
    expect((await readFile(store.path, "utf8")).trim().split("\n")).toHaveLength(1);
  });

  it.each(["generation", "shadow"])("does not initialize over a surviving %s after selector loss", async kind => {
    const root = await directory();
    const store = new WorkerCoordinationStore(root);
    const parent = join(root, "orchestration");
    await mkdir(parent, { mode: 0o700 });
    if (kind === "generation") await mkdir(join(parent, "coordination-sqlite-" + crypto.randomUUID()));
    else await writeFile(join(parent, "coordination-sqlite.shadow"), "{}");
    await expect(store.load()).rejects.toMatchObject({ code: "SCHEMA_VERSION_UNSUPPORTED" });
    await expect(store.append({})).rejects.toMatchObject({ code: "SCHEMA_VERSION_UNSUPPORTED" });
    await expect(lstat(store.path)).rejects.toMatchObject({ code: "ENOENT" });
  });

  it("reports queue, lock, fsync and replay timings without allowing observer failure to affect durability", async () => {
    const samples: Array<{ stage: string; durationMs: number }> = [];
    const store = new WorkerCoordinationStore(await directory(), { onTiming: sample => { samples.push(sample); throw new Error("observer failed"); } });
    await store.append({});
    await store.load();
    expect(samples.map(sample => sample.stage)).toEqual(["append-queue", "lock", "append-fsync", "load-queue", "lock", "replay"]);
    expect(samples.every(sample => Number.isFinite(sample.durationMs) && sample.durationMs >= 0)).toBe(true);
    expect((await readFile(store.path, "utf8")).trim().split("\n")).toHaveLength(1);
  });
  it("migrates stable primary binding, orphans unresolved parent, and replays idempotently", async () => {
    const stateDirectory = await directory();
    const orchestrators = new OrchestratorStore(stateDirectory);
    const parentSessionId = crypto.randomUUID();
    await orchestrators.put({
      key: "workspace:/tmp/repo",
      kind: "primary",
      sessionId: parentSessionId,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/tmp/repo",
      sandbox: "read-only",
      scope: { kind: "workspace", cwd: "/tmp/repo" },
      grant: {
        subjectSessionId: parentSessionId,
        capabilities: ["worker.start"],
        scope: { kind: "workspace", cwd: "/tmp/repo" },
      },
      createdAt: NOW,
      updatedAt: NOW,
    });
    const controlled = session({ parentSessionId });
    const unresolved = session({ parentSessionId: crypto.randomUUID() });
    const first = coordinationRuntime({
      stateDirectory,
      recoveredSessions: [controlled, unresolved],
      orchestrators,
      service: { now: () => NOW },
    });
    await expect(first.start()).resolves.toEqual({ migrated: 2, alreadyMigrated: 0, orphaned: 1 });
    expect(first.service.getSubject(controlled.id)).toMatchObject({
      origin: {
        creatorSessionId: parentSessionId,
        creatorControllerId: "orchestrator:workspace:/tmp/repo",
      },
      lease: {
        state: "active",
        controller: { controllerId: "orchestrator:workspace:/tmp/repo" },
      },
    });
    expect(first.service.getSubject(unresolved.id)?.lease.state).toBe("orphaned");
    const stableIdentity = first.service.getSubject(controlled.id)!.lease.controller!;
    await expect(first.service.acquire({
      mutationId: "replacement-process-reacquire",
      actor: stableIdentity,
      selector: { scope: "single", subjectId: controlled.id },
      controller: stableIdentity,
      reason: "conversation cleared; stable controller family returned",
    })).resolves.toMatchObject({
      outcomes: [{
        code: "ALREADY_CONTROLLED",
        leaseVersion: 2,
        leaseToken: expect.any(String),
      }],
    });

    const restarted = coordinationRuntime({
      stateDirectory,
      recoveredSessions: [controlled, unresolved],
      orchestrators,
      service: { now: () => NOW },
    });
    await expect(restarted.start()).resolves.toEqual({ migrated: 0, alreadyMigrated: 2, orphaned: 1 });
  });

  it("does not overwrite immutable origin for a worker already registered by the coordination path", async () => {
    const stateDirectory = await directory();
    const worker = session({ parentSessionId: crypto.randomUUID() });
    const initial = coordinationRuntime({
      stateDirectory,
      service: { now: () => NOW },
    });
    await initial.start();
    const controller = {
      controllerId: "orchestrator:fleet:peer",
      familyId: "orchestrator:fleet:peer",
      scope: { kind: "fleet" as const, scopeId: "fleet:peer" },
    };
    await initial.service.registerSubject({
      mutationId: `worker-reporting:register:${worker.id}`,
      actor: controller,
      subjectId: worker.id,
      origin: {
        creatorControllerId: "orchestrator:fleet:peer",
        creatorSessionId: worker.parentSessionId,
        taskId: worker.id,
        threadId: worker.id,
        createdAt: worker.createdAt,
      },
      lifecycle: "working",
      resources: {
        sessionId: worker.id,
        worktreePath: worker.cwd,
        eventStreamId: `worker:${worker.id}`,
      },
      controller,
      reason: "register worker reporting channel",
    });

    const restarted = coordinationRuntime({
      stateDirectory,
      recoveredSessions: [worker],
      service: { now: () => NOW },
    });
    await expect(restarted.start()).resolves.toEqual({
      migrated: 0,
      alreadyMigrated: 1,
      orphaned: 0,
    });
    expect(restarted.service.getSubject(worker.id)?.origin.creatorControllerId)
      .toBe("orchestrator:fleet:peer");
  });

  it("ignores only an unterminated crash tail", async () => {
    const stateDirectory = await directory();
    const runtime = coordinationRuntime({ stateDirectory, service: { now: () => NOW } });
    await runtime.start();
    await runtime.service.registerSubject({
      mutationId: "crash-tail-fixture",
      actor: {
        controllerId: "migration",
        familyId: "migration",
        scope: { kind: "fleet", scopeId: "test" },
      },
      subjectId: crypto.randomUUID(),
      origin: {
        creatorControllerId: "migration",
        taskId: "task",
        threadId: "thread",
        createdAt: NOW,
      },
      lifecycle: "queued",
      resources: { eventStreamId: "stream" },
      reason: "fixture",
    });
    await appendFile(runtime.store.path, '{"schemaVersion":1', "utf8");

    await expect(new WorkerCoordinationStore(stateDirectory).load()).resolves.toMatchObject({
      subjects: expect.arrayContaining([expect.objectContaining({ lifecycle: "queued" })]),
    });
  });

  it("fails closed on unsupported versions and duplicate transaction ids", async () => {
    const stateDirectory = await directory();
    const runtime = coordinationRuntime({ stateDirectory, service: { now: () => NOW } });
    await runtime.start();
    await runtime.service.registerSubject({
      mutationId: "version-fixture",
      actor: {
        controllerId: "migration",
        familyId: "migration",
        scope: { kind: "fleet", scopeId: "test" },
      },
      subjectId: crypto.randomUUID(),
      origin: {
        creatorControllerId: "migration",
        taskId: "task",
        threadId: "thread",
        createdAt: NOW,
      },
      lifecycle: "queued",
      resources: { eventStreamId: "stream" },
      reason: "fixture",
    });
    const original = await readFile(runtime.store.path, "utf8");
    await writeFile(runtime.store.path, original.replace('"schemaVersion":1', '"schemaVersion":2'));
    await expect(new WorkerCoordinationStore(stateDirectory).load()).rejects.toEqual(
      expect.objectContaining<Partial<WorkerCoordinationStoreError>>({
        code: "SCHEMA_VERSION_UNSUPPORTED",
      }),
    );

    await writeFile(runtime.store.path, original + original);
    await expect(new WorkerCoordinationStore(stateDirectory).load()).rejects.toEqual(
      expect.objectContaining<Partial<WorkerCoordinationStoreError>>({
        code: "DUPLICATE_TRANSACTION_ID",
      }),
    );
  });

  it("preserves UTF-8 records across stream boundaries and rejects committed blank or malformed lines", async () => {
    const stateDirectory = await directory();
    const store = new WorkerCoordinationStore(stateDirectory);
    await store.append({});
    const original = JSON.parse((await readFile(store.path, "utf8")).trim());
    // Put the first byte of a multibyte character at the final byte of a stream chunk.
    const json = JSON.stringify(original);
    const prefix = json.slice(0, -1) + ',"extra":"';
    const body = " ".repeat(64 * 1024 - 1 - prefix.length) + prefix + '€"}\r\n';
    await writeFile(store.path, body);
    await expect(store.load()).resolves.toMatchObject({ subjects: [] });
    await appendFile(store.path, "\n");
    await expect(store.load()).rejects.toMatchObject({ code: "STORE_CORRUPT", line: 2 });
    await writeFile(store.path, body + "{bad}\n");
    await expect(store.load()).rejects.toMatchObject({ code: "STORE_CORRUPT", line: 2 });
  });
});
