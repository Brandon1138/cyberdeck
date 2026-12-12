import { constants, type BigIntStats } from "node:fs";
import { lstat, mkdir, open, readdir, rename } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { z } from "zod";
import {
  CheckpointRequestSchema, ControllerLivenessSchema, MutationReceiptSchema, OwnershipAuditRecordSchema,
  OwnershipSubjectSchema, StoredWorkerEventSchema, WORKER_COORDINATION_SCHEMA_VERSION,
} from "../src/domain/worker-coordination.js";
import { WorkerHandoffSchema } from "../src/domain/worker-handoff.js";
import { committedFileLines } from "../src/persistence/complete-jsonl-lines.js";
import { tryAcquireFileLock } from "../src/persistence/journal-exclusivity.js";

// src/persistence/worker-coordination-store.ts:93,309-310,338-345. Only .archive is a
// published recovery copy. A crash before rename can leave it linked to live state.
const journal = "worker-coordination-v1.jsonl";
const journals = new Set([journal, "bindings.jsonl", "instructions.jsonl", "workflow-runs.jsonl",
  "workflow-messages.jsonl", "scout-egress-grants.jsonl", "modal-answer-grants.jsonl",
  "orchestrator-notifications-v1.jsonl", "strigoi/records.jsonl", "strigoi/sources.jsonl"]);
const sidecars = new Set(["strigoi/sources.json", "strigoi/sources.json.initialized",
  "strigoi/sources.jsonl.initialized", "strigoi/sources.jsonl.head", "strigoi/evidence-safety.json"]);
const uuid = "[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}";
const checkpoint = new RegExp("^worker-coordination-v1\\.jsonl\\." + uuid + "\\.(archive|checkpoint)$");

function classify(name: string) {
  if (journals.has(name)) return "live-journal";
  if (sidecars.has(name) || /^attention-v1\/[a-f0-9]{64}\.json$/.test(name)
    || /^worker-coordination-v1\.jsonl\.lock\.sqlite(?:-journal|-wal|-shm)?$/.test(name)) return "live-support";
  if (checkpoint.test(name)) return name.endsWith(".archive") ? "checkpoint-archive" : "checkpoint-temp";
  if (name === "worker-coordination-audits-archive.jsonl") return "audit-archive";
  if (/^(?:worker-coordination[^/]*[.-])?backup-\d{8}(?:\.jsonl)?$/.test(name)
    || /\.(?:bak|backup)$/.test(name)) return "backup";
  if (/\.\d+\.jsonl$|\.jsonl\.\d+$/.test(name)) return "rotated-copy";
  if (name.endsWith(".archive")) return "other-archive";
  return "unknown";
}

type Entry = {
  name: string;
  kind: string;
  brokerReference: "yes" | "no" | "unknown";
  info: BigIntStats;
  move: boolean;
  reason: string;
};

async function inventory(directory: string, prefix = "", files: Entry[] = []) {
  for (const child of (await readdir(join(directory, prefix))).sort()) {
    const name = join(prefix, child);
    const info = await lstat(join(directory, name), { bigint: true });
    if (info.isDirectory()) {
      await inventory(directory, name, files);
      continue;
    }
    const kind = info.isFile() ? classify(name) : "non-regular";
    const live = classify(name).startsWith("live-");
    const knownCopy = ["checkpoint-archive", "audit-archive", "backup", "rotated-copy"].includes(kind);
    files.push({ name, kind, info, move: false,
      brokerReference: live ? "yes" : knownCopy ? "no" : "unknown",
      reason: live ? "broker path" : "outside checkpoint policy" });
  }
  return files;
}

// Mirror the private envelope in worker-coordination-store.ts:30-46,356-441.
// Calling store.load() here could itself checkpoint the journal during dry-run.
const envelope = z.strictObject({
  schemaVersion: z.literal(WORKER_COORDINATION_SCHEMA_VERSION),
  recordType: z.literal("worker-coordination.transaction"),
  transactionId: z.uuid(), persistedAt: z.iso.datetime(),
  subjects: OwnershipSubjectSchema.array().default([]),
  events: StoredWorkerEventSchema.array().default([]),
  checkpoints: CheckpointRequestSchema.array().default([]),
  liveness: ControllerLivenessSchema.array().default([]),
  handoffs: WorkerHandoffSchema.array().default([]),
  audits: OwnershipAuditRecordSchema.array().default([]),
  receipts: MutationReceiptSchema.array().default([]),
});
type Transaction = z.infer<typeof envelope>;

function checkVersions(value: unknown): void {
  if (!value || typeof value !== "object") return;
  if ("schemaVersion" in value && typeof value.schemaVersion === "number"
    && value.schemaVersion !== WORKER_COORDINATION_SCHEMA_VERSION) throw new Error("unsupported version");
  for (const child of Object.values(value)) checkVersions(child);
}

function unchanged(before: BigIntStats, after: BigIntStats) {
  return before.dev === after.dev && before.ino === after.ino && before.size === after.size
    && before.ctimeNs === after.ctimeNs && before.mtimeNs === after.mtimeNs;
}

async function* transactions(directory: string, entry: Entry) {
  const file = await open(join(directory, entry.name), constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    if (!unchanged(entry.info, await file.stat({ bigint: true }))) throw new Error("file changed");
    const ids = new Set<string>();
    for await (const line of committedFileLines(file, { tail() { throw new Error("torn record"); } })) {
      const raw: unknown = JSON.parse(line);
      checkVersions(raw);
      const tx = envelope.parse(raw);
      if (ids.has(tx.transactionId)) throw new Error("duplicate transaction");
      ids.add(tx.transactionId);
      yield tx;
    }
  } finally { await file.close(); }
}

// Checkpoint filter retains first and last transaction for each key (store:267-300).
// Every omitted key must already exist and must reappear in a later live transaction.
function matches(old: Transaction, current: Transaction, seen: Set<string>, missing: Set<string>) {
  if (old.transactionId !== current.transactionId || old.persistedAt !== current.persistedAt
    || !isDeepStrictEqual(old.audits, current.audits) || !isDeepStrictEqual(old.receipts, current.receipts)) return false;
  function snapshots<T>(field: string, before: T[], after: T[], key: (item: T) => string) {
    const id = (item: T) => field + ":" + key(item);
    const kept = new Set(after.map(id));
    if (!isDeepStrictEqual(before.filter(item => kept.has(id(item))), after)) return false;
    for (const item of before) {
      const k = id(item);
      if (kept.has(k)) { seen.add(k); missing.delete(k); }
      else if (!seen.has(k)) return false;
      else missing.add(k);
    }
    return true;
  }
  return snapshots("subjects", old.subjects, current.subjects, s => s.subjectId)
    && snapshots("events", old.events, current.events, e => e.eventId)
    && snapshots("checkpoints", old.checkpoints, current.checkpoints, c => c.workerId + "\0" + c.correlationId)
    && snapshots("liveness", old.liveness, current.liveness, l => l.controller.controllerId)
    && snapshots("handoffs", old.handoffs, current.handoffs, h => h.handoffId);
}

async function superseded(directory: string, copy: Entry, live: Entry) {
  const seen = new Set<string>(), missing = new Set<string>();
  const current = transactions(directory, live);
  try {
    for await (const old of transactions(directory, copy)) {
      const next = await current.next();
      if (next.done || !matches(old, next.value, seen, missing)) return false;
    }
    // Later checkpoints may remove the final snapshot from the old prefix.
    for await (const tx of current) {
      if (missing.size && !matches(tx, tx, seen, missing)) return false;
    }
    return missing.size === 0;
  } finally { await current.return(undefined); }
}

async function verify(directory: string, entry: Entry) {
  if (!unchanged(entry.info, await lstat(join(directory, entry.name), { bigint: true }))) {
    throw new Error("Inventory changed. Rerun after writers stop.");
  }
}

async function plan(directory: string, files: Entry[]) {
  const live = files.find(item => item.name === journal && item.kind === "live-journal");
  const unsafe = files.some(item => item.info.isSymbolicLink()
    && (item.brokerReference === "yes" || item.name === "strigoi" || item.name === "attention-v1"));
  for (const copy of files.filter(item => item.kind === "checkpoint-archive")) {
    if (!live || unsafe) {
      copy.reason = "missing live journal or indirect broker path";
      copy.brokerReference = "unknown";
    } else if (copy.info.nlink !== 1n) {
      copy.brokerReference = copy.info.ino === live.info.ino && copy.info.dev === live.info.dev ? "yes" : "unknown";
      copy.reason = "hard link";
    } else if (!copy.info.size || copy.info.mtimeNs > live.info.mtimeNs) {
      copy.reason = "empty or newer than live";
    } else {
      try {
        copy.move = await superseded(directory, copy, live);
        copy.reason = copy.move ? "verified checkpoint history" : "divergent history";
      } catch {
        copy.reason = "unreadable, changed or invalid journal";
      }
    }
  }
  // Dry runs can overlap broker appends. Invalidate the whole proposed batch if
  // the authority changed even while a later candidate was being checked.
  if (live) {
    const moves = files.filter(item => item.move);
    try {
      for (const copy of moves) await verify(directory, copy);
      if (moves.length) await verify(directory, live);
    } catch {
      for (const copy of moves) {
        copy.move = false;
        copy.reason = "inventory changed, rerun offline";
      }
    }
  }
  return live;
}

async function lock(path: string) {
  const info = await lstat(path).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== "ENOENT") throw error;
  });
  if (info && (!info.isFile() || info.nlink !== 1)) throw new Error("Unsafe lock path");
  const release = await tryAcquireFileLock(path);
  if (!release) throw new Error("Broker lock held or journal busy. Stop all writers before applying.");
  return release;
}

export async function coordinationArchives(stateDirectory: string, apply = false) {
  if (!stateDirectory.trim()) throw new Error("Explicit state directory required");
  const root = resolve(stateDirectory);
  const directory = join(root, "orchestration");
  if (!(await lstat(root)).isDirectory() || !(await lstat(directory)).isDirectory()) {
    throw new Error("Expected existing state and orchestration directories");
  }
  const release = apply ? await lock(join(root, "broker.lock.sqlite")) : undefined;
  try {
    const unlock = apply ? await lock(join(directory, journal + ".lock.sqlite")) : undefined;
    try {
      const files = await inventory(directory);
      const live = await plan(directory, files);
      const moves = files.filter(item => item.move);
      const destination = join(root, "orchestration-pruned-" + new Date().toISOString().replaceAll(":", "-"));
      if (apply && live && moves.length) {
        await mkdir(destination, { mode: 0o700 });
        for (const copy of moves) {
          await verify(directory, live);
          await verify(directory, copy);
          await rename(join(directory, copy.name), join(destination, copy.name));
        }
      }
      return {
        mode: apply ? "apply" : "dry-run", destination: moves.length ? destination : null,
        moveCount: moves.length, moveBytes: moves.reduce((total, item) => total + Number(item.info.size), 0),
        files: files.map(({ info, move, ...item }) => ({
          ...item, bytes: Number(info.size), mtime: info.mtime.toISOString(),
          action: move ? (apply ? "moved" : "would-move") : "keep",
        })),
      };
    } finally { unlock?.(); }
  } finally { release?.(); }
}

async function main(args: string[]) {
  const apply = args.length === 3 && (args[0] === "--apply" || args[2] === "--apply");
  const rest = apply && args[0] === "--apply" ? args.slice(1) : args;
  if ((!apply && args.length !== 2) || rest[0] !== "--state-dir" || !rest[1]?.trim()
    || rest[1].startsWith("-")) {
    throw new Error("Usage: node --import tsx scripts/coordination-archives.ts --state-dir <directory> [--apply]");
  }
  console.log(JSON.stringify(await coordinationArchives(rest[1], apply), null, 2));
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  main(process.argv.slice(2)).catch(error => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}
