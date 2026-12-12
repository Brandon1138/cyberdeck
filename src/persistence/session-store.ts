import { createHash, randomUUID } from "node:crypto";
import type { BigIntStats } from "node:fs";
import { open, rename, rm, stat, statfs, type FileHandle } from "node:fs/promises";
import { dirname, join } from "node:path";
import { z } from "zod";
import { SessionRecordSchema, type SessionRecord } from "../domain/session.js";
import { ensurePrivateDirectory, openPrivateAppendFile } from "./private-files.js";
import { ValidatedJournal } from "./validated-journal.js";

const Header = z.object({ eventId: z.uuid(), persistedAt: z.iso.datetime() });
const Legacy = Header.extend({
  schemaVersion: z.literal(1).optional(),
  recordType: z.literal("session.snapshot"),
  record: SessionRecordSchema,
});
const Deleted = Header.extend({
  schemaVersion: z.literal([1, 2]).optional(),
  recordType: z.literal("session.deleted"),
  sessionId: z.uuid(),
});

// A v2 snapshot either defines a field inline, clears it by omission, or names its
// last value in this session. Never keep a dictionary of obsolete prompts in RAM.
// Use a new payload key so a v1 reader cannot silently drop referenced fields.
const Reference = z.strictObject({ sha256: z.string().regex(/^[0-9a-f]{64}$/) });
const Snapshot = Header.extend({
  schemaVersion: z.literal(2),
  recordType: z.literal("session.snapshot"),
  snapshot: SessionRecordSchema.extend({
    providerInstructions: z.union([Reference, SessionRecordSchema.shape.providerInstructions]),
    launchRecord: z.union([Reference, SessionRecordSchema.shape.launchRecord]),
  }),
});

type RecordData = z.infer<typeof SessionRecordSchema>;
const digest = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");

interface Field<T> { value: T; hash?: string }
function isReference(value: unknown): value is z.infer<typeof Reference> {
  return typeof value === "object" && value !== null && "sha256" in value;
}

// Hash inline data only on first reference. A long run of tiny snapshots should
// not re-hash a 20 KiB prompt on every row during replay.
function resolveField<T>(field: T | z.infer<typeof Reference>, previous?: Field<T>): Field<T> {
  if (!isReference(field)) return { value: field };
  if (!previous || previous.value === undefined || (previous.hash ??= digest(previous.value)) !== field.sha256) {
    throw new Error("Invalid session field reference");
  }
  return previous;
}

// Verify every row from the earliest field definition through the tail.
// Any intervening id could have changed the context of a later reference.
function checkpoint(start: number, seed: string, body: string) {
  return { start, seed, end: start + Buffer.byteLength(body),
    hash: createHash("sha256").update(seed).update(body).digest("hex") };
}
type Checkpoint = ReturnType<typeof checkpoint>;
interface Evidence { instructions: Checkpoint; launch: Checkpoint }
const earliest = ({ instructions, launch }: Evidence) => instructions.start < launch.start ? instructions : launch;

async function matches(file: FileHandle, from: Checkpoint, through = from): Promise<boolean> {
  let position = Math.max(0, from.start - 1), seed = from.seed;
  const buffer = Buffer.allocUnsafe(Math.min(64 * 1024, through.end - position));
  let hash = createHash("sha256").update(seed);
  while (position < through.end) {
    const { bytesRead } = await file.read(buffer, 0, Math.min(buffer.length, through.end - position), position);
    if (!bytesRead) return false;
    let start = position < from.start ? 1 : 0;
    if (start && buffer[0] !== 10) return false;
    const bytes = buffer.subarray(0, bytesRead);
    if (position + bytesRead === through.end && bytes[bytesRead - 1] !== 10) return false;
    let newline: number;
    while ((newline = bytes.indexOf(10, start)) !== -1) {
      seed = hash.update(bytes.subarray(start, newline + 1)).digest("hex");
      hash = createHash("sha256").update(seed);
      start = newline + 1;
    }
    hash.update(bytes.subarray(start));
    position += bytesRead;
  }
  return seed === through.hash;
}

interface Latest {
  record: RecordData;
  evidence: Evidence;
  instructions: Field<RecordData["providerInstructions"]>;
  launch: Field<RecordData["launchRecord"]>;
}

interface Projection {
  records: RecordData[];
  evidence: Map<string, Evidence>;
  tail: Checkpoint | undefined;
  lines: number;
}

async function projectCatalog(lines: AsyncIterable<string>): Promise<Projection> {
  const latest = new Map<string, Latest>();
  let lineNumber = 0;
  let tail: Checkpoint | undefined;
  for await (const line of lines) {
    lineNumber++;
    const point: Checkpoint = checkpoint(tail?.end ?? 0, tail?.hash ?? "", line + "\n");
    tail = point;
    if (line.trim() === "") continue;
    try {
      const row = JSON.parse(line);
      if (row.recordType === "session.deleted") {
        latest.delete(Deleted.parse(row).sessionId);
      } else if (row.schemaVersion === 2) {
        const { snapshot } = Snapshot.parse(row);
        const previous = latest.get(snapshot.id);
        const instructions = resolveField(snapshot.providerInstructions, previous?.instructions);
        const launch = resolveField(snapshot.launchRecord, previous?.launch);
        const record: RecordData = { ...snapshot, providerInstructions: instructions.value, launchRecord: launch.value };
        if (record.providerInstructions === undefined) delete record.providerInstructions;
        if (record.launchRecord === undefined) delete record.launchRecord;
        latest.set(snapshot.id, { record, instructions, launch, evidence: {
          instructions: isReference(snapshot.providerInstructions) ? previous!.evidence.instructions : point,
          launch: isReference(snapshot.launchRecord) ? previous!.evidence.launch : point,
        } });
      } else {
        const { record } = Legacy.parse(row);
        latest.set(record.id, { record,
          evidence: { instructions: point, launch: point },
          instructions: { value: record.providerInstructions }, launch: { value: record.launchRecord },
        });
      }
    } catch (error) {
      throw new Error(`Invalid session catalog record at line ${lineNumber}`, { cause: error });
    }
  }
  const records = [...latest.values()].map(({ record }) => record);
  const evidence = new Map([...latest].map(([id, value]) => [id, value.evidence]));
  return { records, lines: lineNumber, evidence, tail };
}

type HeaderData = z.infer<typeof Header>;
function encode(header: HeaderData, record: RecordData, previous?: Fingerprint, next?: Fingerprint): string {
  const snapshot: z.infer<typeof Snapshot>["snapshot"] = { ...record };
  if (previous?.instructions && next?.instructions === previous.instructions) {
    snapshot.providerInstructions = { sha256: previous.instructions };
  }
  if (previous?.launch && next?.launch === previous.launch) {
    snapshot.launchRecord = { sha256: previous.launch };
  }
  return JSON.stringify({ schemaVersion: 2, recordType: "session.snapshot", ...header, snapshot }) + "\n";
}

const sampleHeader = { eventId: "00000000-0000-4000-8000-000000000000", persistedAt: "2000-01-01T00:00:00.000Z" };
function fingerprint(record: RecordData, hash = digest(record)) {
  return {
    hash,
    instructions: record.providerInstructions === undefined ? undefined : digest(record.providerInstructions),
    launch: record.launchRecord === undefined ? undefined : digest(record.launchRecord),
    bytes: Buffer.byteLength(encode(sampleHeader, record)),
  };
}
type Fingerprint = ReturnType<typeof fingerprint>;
type Mutation = { id: string; put?: { data: RecordData; entry: Fingerprint; reuse: boolean } };

const version = (file: BigIntStats | undefined) => file &&
  `${file.dev}:${file.ino}:${file.size}:${file.mtimeNs}:${file.ctimeNs}`;
const inspect = (path: string) => stat(path, { bigint: true }).catch((error: NodeJS.ErrnoException) => {
  if (error.code === "ENOENT") return undefined;
  throw error;
});

class WriteIndex {
  readonly entries = new Map<string, Fingerprint & { evidence: Evidence; checkedAt?: number }>();
  liveBytes = 0;
  validated = true;

  constructor(public file: BigIntStats | undefined, public tail: Checkpoint | undefined) {}

  update(id: string, entry?: Fingerprint & { evidence: Evidence }): void {
    this.liveBytes += (entry?.bytes ?? 0) - (this.entries.get(id)?.bytes ?? 0);
    if (entry) this.entries.set(id, { ...entry, checkedAt: this.bytes });
    else this.entries.delete(id);
  }

  get bytes(): number { return Number(this.file?.size ?? 0); }
  get committedBytes(): number { return this.tail?.end ?? 0; }
}

export interface SessionStoreOptions {
  now?: () => string;
  idFactory?: () => string;
}

/** One broker writer. Serialize validation, deduplication, fsynced appends and rewrites together. */
export class SessionStore {
  readonly path: string;
  private readonly catalog: ValidatedJournal<Projection>;
  private writeTail = Promise.resolve();
  private index: WriteIndex | undefined;
  private needsSync = false;
  private syncedVersion: string | undefined;
  private retryCompactionAt = 0;

  constructor(stateDirectory: string, private readonly options: SessionStoreOptions = {}) {
    this.path = join(stateDirectory, "sessions", "catalog.jsonl");
    this.catalog = new ValidatedJournal(this.path, { lines: projectCatalog });
  }

  async put(record: SessionRecord): Promise<void> {
    // Capture and normalize mutable caller input before waiting behind another write.
    const data = SessionRecordSchema.parse(record);
    await this.enqueue(async () => {
      const index = await this.indexForPut(data.id);
      const previous = index.entries.get(data.id);
      const hash = digest(data);
      if (previous?.hash === hash) {
        if (this.syncedVersion !== version(index.file)) await this.syncExisting(index.file, data.id, hash);
        return;
      }
      const next = fingerprint(data, hash);
      // Refresh long chains inline. Allow at least two live sets to avoid
      // re-embedding every prompt when many different sessions take turns.
      const reuse = !!previous && index.committedBytes - earliest(previous.evidence).end < Math.max(512 * 1024, 2 * index.liveBytes);
      const body = encode(this.header(), data, reuse ? previous : undefined, next);
      await this.append(index, body, { id: data.id, put: { data, entry: next, reuse } });
    });
  }

  async delete(sessionId: string): Promise<void> {
    const row = Deleted.parse({ schemaVersion: 2, recordType: "session.deleted", ...this.header(), sessionId });
    await this.enqueue(async () => {
      await this.append(await this.currentIndex(), JSON.stringify(row) + "\n", { id: sessionId });
    });
  }

  load(): Promise<SessionRecord[]> {
    return this.enqueue(async () => (await this.read()).records);
  }

  /** Startup retention supplies the exact surviving set from the preceding load. */
  async compact(records: readonly SessionRecord[]): Promise<void> {
    const retained = records.map(record => SessionRecordSchema.parse(record));
    await this.enqueue(async () => {
      const index = this.index ?? (await this.read()).index;
      await this.rewrite(retained, index);
    });
  }

  /** Startup can reclaim a high ratio even below the steady-state write floor. */
  compactIfNeeded(): Promise<void> {
    return this.enqueue(async () => {
      const index = this.index ?? (await this.read()).index;
      await this.assertVersion(index.file);
      if (index.bytes > 4 * index.liveBytes && performance.now() >= this.retryCompactionAt) {
        await this.tryCompact(index);
      }
    });
  }

  /** Offline maintenance holds the broker lock for this entire operation. */
  compactCurrentCatalog() {
    return this.enqueue(() => this.compactCurrent());
  }

  private async compactCurrent() {
    const { records, lines, index } = await this.read();
    const before = { lines, bytes: index.bytes };
    const after = await this.rewrite(records, index);
    return { before, after };
  }

  private header(): HeaderData {
    return Header.parse({
      eventId: this.options.idFactory?.() ?? randomUUID(),
      persistedAt: this.options.now?.() ?? new Date().toISOString(),
    });
  }

  private async read() {
    const file = await inspect(this.path);
    const projection = await this.catalog.read();
    await this.assertVersion(file);
    // A post-append stat cannot vouch for a concurrently edited prefix.
    // Always replace a writer-derived index after a validated replay.
    if (!this.index?.validated || version(this.index.file) !== version(file)) {
      const index = new WriteIndex(file, projection.tail);
      for (const record of projection.records) {
        index.update(record.id, { ...fingerprint(record), evidence: projection.evidence.get(record.id)! });
      }
      this.index = index;
    }
    return { ...projection, index: this.index };
  }

  private async assertVersion(expected: BigIntStats | undefined): Promise<void> {
    if (version(expected) !== version(await inspect(this.path))) throw new Error("Session catalog changed");
  }

  // Replay proves readability only. A complete row or a replacement inode can
  // survive a failed sync in the page cache across a broker restart.
  private async syncExisting(file: BigIntStats | undefined, id?: string, hash?: string): Promise<void> {
    if (!file) throw new Error("Session catalog changed");
    await ensurePrivateDirectory(dirname(this.path));
    const handle = await open(this.path, "r");
    try {
      if (version(await handle.stat({ bigint: true })) !== version(file)) throw new Error("Session catalog changed");
      if ((file.mode & 0o7777n) !== 0o600n) {
        await handle.chmod(0o600);
        file = await handle.stat({ bigint: true });
        // chmod changes ctime. Revalidate before acknowledging the repaired version.
        if (id && (await this.read()).index.entries.get(id)?.hash !== hash) throw new Error("Session catalog changed");
      }
      await handle.sync();
      await this.syncDirectory();
      await this.assertVersion(file);
    } finally { await handle.close(); }
    this.syncedVersion = version(file);
  }

  private async currentIndex(): Promise<WriteIndex> {
    if (this.index && version(this.index.file) === version(await inspect(this.path))) return this.index;
    return (await this.read()).index;
  }

  private async indexForPut(id: string): Promise<WriteIndex> {
    const index = await this.currentIndex();
    const entry = index.entries.get(id);
    if (!entry || index.validated || entry.checkedAt === index.bytes) return index;
    if (!await this.verify(index.file, earliest(entry.evidence), index.tail!)) return (await this.read()).index;
    entry.checkedAt = index.bytes;
    return index;
  }

  private async verify(expected: BigIntStats | undefined, from: Checkpoint, tail: Checkpoint, writer?: FileHandle) {
    const file = await open(this.path, "r");
    try {
      if (version(await file.stat({ bigint: true })) !== version(expected)) throw new Error("Session catalog changed");
      const valid = await matches(file, from, tail);
      // A prefix edit may have orphaned our reference. Retract only our
      // byte-identical last line, never an edited row or another writer's tail.
      const ownTail = !valid && writer && expected?.size === BigInt(tail.end) && await matches(file, tail);
      await this.assertVersion(expected);
      if (ownTail) {
        await writer.truncate(tail.start);
        await writer.sync();
      }
      return valid;
    } finally { await file.close(); }
  }

  // Publish a threshold-crossing mutation in the replacement itself. A failed
  // pre-publication rewrite must never reject a mutation already on disk.
  private async tryCompact(previous: WriteIndex, mutation?: Mutation): Promise<boolean> {
    const { records, index } = await this.read();
    if (version(previous.file) !== version(index.file)) throw new Error("Session catalog changed");
    const live = new Map(records.map(record => [record.id, record]));
    if (mutation?.put) live.set(mutation.id, mutation.put.data);
    else if (mutation) live.delete(mutation.id);
    try {
      await this.rewrite([...live.values()], index);
      return true;
    } catch (error) {
      const { code, syscall } = error as NodeJS.ErrnoException;
      if ((code !== "ENOSPC" && code !== "EDQUOT") || syscall === "fsync" || this.needsSync) throw error;
      // Only a resource failure with the original validated file still in place
      // may defer maintenance. Offline and retention rewrites stay mandatory.
      await this.assertVersion(index.file);
      this.retryCompactionAt = performance.now() + 60_000;
      console.warn(`Session catalog compaction deferred for 60s: ${String(error)}`);
      return false;
    }
  }

  private async append(index: WriteIndex, body: string, mutation: Mutation): Promise<void> {
    const { id, put } = mutation;
    const entry = put?.entry;
    const basedOn = index.entries.get(id)?.hash;
    // Never splice a new row onto an uncommitted crash tail.
    if (index.bytes !== index.committedBytes) {
      await this.compactCurrent();
      index = await this.currentIndex();
    }
    const liveBytes = index.liveBytes - (index.entries.get(id)?.bytes ?? 0) + (entry?.bytes ?? 0);
    if (index.bytes + Buffer.byteLength(body) > Math.max(4 * liveBytes, 64 * 1024 * 1024) &&
        performance.now() >= this.retryCompactionAt) {
      if (await this.tryCompact(index, mutation)) return;
      index = await this.currentIndex();
    }
    const handle = await openPrivateAppendFile(this.path);
    try {
      const before = await handle.stat({ bigint: true });
      // The private-file helper can repair legacy permissions, changing ctime.
      // Revalidate the repaired file before trusting a prepared field reference.
      if (index.file && (index.file.mode & 0o7777n) !== 0o600n) {
        index = (await this.read()).index;
      }
      if (index.entries.get(id)?.hash !== basedOn || index.bytes !== index.committedBytes ||
          (index.file ? version(before) !== version(index.file) : before.size !== 0n)) {
        throw new Error("Session catalog changed before append");
      }
      this.needsSync = true;
      await handle.writeFile(body, "utf8");
      const written = await handle.stat({ bigint: true });
      await handle.sync();
      if (!index.file || this.syncedVersion !== version(index.file)) await this.syncDirectory();
      const after = await handle.stat({ bigint: true });
      const row = checkpoint(index.committedBytes, index.tail?.hash ?? "", body);
      // Check the previous chain even when this row refreshes it inline.
      const previous = index.entries.get(id);
      const from = previous ? earliest(previous.evidence) : row;
      if (after.size !== BigInt(row.end) || !await this.verify(after, from, row, handle)) {
        throw new Error("Session catalog changed during append");
      }
      const prior = put?.reuse ? previous : undefined;
      const evidence = {
        instructions: prior?.instructions && prior.instructions === entry?.instructions ? prior.evidence.instructions : row,
        launch: prior?.launch && prior.launch === entry?.launch ? prior.evidence.launch : row,
      };
      if (version(written) !== version(after)) {
        await this.read();
        await this.syncExisting(after);
      } else {
        this.syncedVersion = version(after);
        index.validated = false;
        index.file = after;
        index.tail = row;
        index.update(id, entry && { ...entry, evidence });
      }
    } finally { await handle.close(); }
    this.needsSync = false;
  }

  private async rewrite(records: readonly RecordData[], previous: WriteIndex) {
    await ensurePrivateDirectory(dirname(this.path));
    // Size the actual output, not the historical input. Keep only the small
    // headers for the second pass, never an additional catalog-sized string.
    let bytes = 0;
    const headers = records.map(record => {
      const header = this.header();
      bytes += Buffer.byteLength(encode(header, record));
      return header;
    });
    const { bavail, bsize } = await statfs(dirname(this.path), { bigint: true });
    if (bavail * bsize < BigInt(bytes)) {
      throw Object.assign(new Error(`Insufficient disk space for session catalog (${bytes} bytes required)`), { code: "ENOSPC" });
    }
    const temporary = `${this.path}.compact-${randomUUID()}`;
    const handle = await open(temporary, "wx", 0o600);
    let pending = true;
    try {
      for (const [i, record] of records.entries()) {
        await handle.writeFile(encode(headers[i]!, record), "utf8");
      }
      const written = await handle.stat({ bigint: true });
      await handle.sync();
      await this.assertVersion(previous.file);
      await rename(temporary, this.path);
      pending = false;
      this.needsSync = true;
      await this.syncDirectory();
      const published = await handle.stat({ bigint: true });
      if (published.size !== written.size || published.mtimeNs !== written.mtimeNs) throw new Error("Session catalog changed");
      await this.assertVersion(published);
      this.syncedVersion = version(published);
      this.needsSync = false;
      // Never associate a cached digest with a path stat taken after rename.
      // Re-seed from the replacement inode on the next read or write.
      this.index = undefined;
      return { lines: records.length, bytes };
    } finally {
      // Cleanup must neither undo a published success nor mask a durability failure.
      if (pending) {
        try {
          const file = await handle.stat({ bigint: true });
          const path = await inspect(temporary);
          if (path?.dev === file.dev && path.ino === file.ino) await rm(temporary, { force: true });
        } catch (error) { console.warn("Session catalog temp removal failed", error); }
      }
      await handle.close().catch(error => console.warn("Session catalog temp close failed", error));
    }
  }

  private async syncDirectory(): Promise<void> {
    const parent = await open(dirname(this.path), "r");
    try { await parent.sync(); } finally { await parent.close(); }
  }

  private enqueue<T>(work: () => Promise<T>): Promise<T> {
    const operation = this.writeTail.then(async () => {
      // A failed sync can still leave visible bytes. Never acknowledge them via a dedup hit.
      if (this.needsSync) {
        await this.syncExisting(await inspect(this.path));
        this.needsSync = false;
      }
      return work();
    });
    this.writeTail = operation.then(() => {}, () => { this.index = undefined; });
    return operation;
  }
}
