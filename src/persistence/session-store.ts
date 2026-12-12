import { createHash, randomUUID } from "node:crypto";
import type { BigIntStats } from "node:fs";
import { open, rename, rm, stat, statfs } from "node:fs/promises";
import { dirname, join } from "node:path";
import { z } from "zod";
import { SessionRecordSchema, type SessionRecord } from "../domain/session.js";
import { syncPrivateFile } from "./atomic-private-file.js";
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

interface Latest {
  record: RecordData;
  instructions: Field<RecordData["providerInstructions"]>;
  launch: Field<RecordData["launchRecord"]>;
}

interface Projection {
  records: RecordData[];
  lines: number;
  committedBytes: number;
}

async function projectCatalog(lines: AsyncIterable<string>): Promise<Projection> {
  const latest = new Map<string, Latest>();
  let lineNumber = 0, committedBytes = 0;
  for await (const line of lines) {
    lineNumber++;
    committedBytes += Buffer.byteLength(line) + 1;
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
        latest.set(snapshot.id, { record, instructions, launch });
      } else {
        const { record } = Legacy.parse(row);
        latest.set(record.id, { record,
          instructions: { value: record.providerInstructions }, launch: { value: record.launchRecord },
        });
      }
    } catch (error) {
      throw new Error(`Invalid session catalog record at line ${lineNumber}`, { cause: error });
    }
  }
  const records = [...latest.values()].map(({ record }) => record);
  return { records, lines: lineNumber, committedBytes };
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

const version = (file: BigIntStats | undefined) => file &&
  `${file.dev}:${file.ino}:${file.size}:${file.mtimeNs}:${file.ctimeNs}`;
const inspect = (path: string) => stat(path, { bigint: true }).catch((error: NodeJS.ErrnoException) => {
  if (error.code === "ENOENT") return undefined;
  throw error;
});

class WriteIndex {
  readonly entries = new Map<string, Fingerprint>();
  liveBytes = 0;
  validated = true;

  constructor(public file: BigIntStats | undefined, public committedBytes: number) {}

  update(id: string, entry?: Fingerprint): void {
    this.liveBytes += (entry?.bytes ?? 0) - (this.entries.get(id)?.bytes ?? 0);
    if (entry) this.entries.set(id, entry);
    else this.entries.delete(id);
  }

  get bytes(): number { return Number(this.file?.size ?? 0); }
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

  constructor(stateDirectory: string, private readonly options: SessionStoreOptions = {}) {
    this.path = join(stateDirectory, "sessions", "catalog.jsonl");
    this.catalog = new ValidatedJournal(this.path, { lines: projectCatalog });
  }

  async put(record: SessionRecord): Promise<void> {
    // Capture and normalize mutable caller input before waiting behind another write.
    const data = SessionRecordSchema.parse(record);
    await this.enqueue(async () => {
      const index = await this.currentIndex();
      const previous = index.entries.get(data.id);
      const hash = digest(data);
      if (previous?.hash === hash) return;
      const next = fingerprint(data, hash);
      await this.append(index, encode(this.header(), data, previous, next), data.id, next);
    });
  }

  async delete(sessionId: string): Promise<void> {
    const row = Deleted.parse({ schemaVersion: 2, recordType: "session.deleted", ...this.header(), sessionId });
    await this.enqueue(async () => {
      await this.append(await this.currentIndex(), JSON.stringify(row) + "\n", sessionId);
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
      const index = await this.currentIndex();
      if (index.bytes > 4 * index.liveBytes) await this.compactCurrent();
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
      const index = new WriteIndex(file, projection.committedBytes);
      for (const record of projection.records) index.update(record.id, fingerprint(record));
      this.index = index;
    }
    return { ...projection, index: this.index };
  }

  private async assertVersion(expected: BigIntStats | undefined): Promise<void> {
    if (version(expected) !== version(await inspect(this.path))) throw new Error("Session catalog changed");
  }

  private async currentIndex(): Promise<WriteIndex> {
    if (this.index && version(this.index.file) === version(await inspect(this.path))) return this.index;
    return (await this.read()).index;
  }

  private async append(index: WriteIndex, body: string, id: string, entry?: Fingerprint): Promise<void> {
    const basedOn = index.entries.get(id)?.hash;
    // Never splice a new row onto an uncommitted crash tail.
    if (index.bytes !== index.committedBytes) {
      await this.compactCurrent();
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
      await handle.sync();
      const after = await handle.stat({ bigint: true });
      if (after.size !== before.size + BigInt(Buffer.byteLength(body))) throw new Error("Session catalog changed during append");
      await this.assertVersion(after);
      if (!index.file) await this.syncDirectory();
      index.validated = false;
      index.file = after;
      index.committedBytes = index.bytes;
      index.update(id, entry);
    } finally { await handle.close(); }
    this.needsSync = false;
    if (index.bytes > Math.max(4 * index.liveBytes, 64 * 1024 * 1024)) await this.compactCurrent();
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
    if (bavail * bsize < BigInt(bytes)) throw new Error(`Insufficient disk space for session catalog (${bytes} bytes required)`);
    const temporary = `${this.path}.compact-${randomUUID()}`;
    const handle = await open(temporary, "wx", 0o600);
    try {
      try {
        for (const [i, record] of records.entries()) {
          await handle.writeFile(encode(headers[i]!, record), "utf8");
        }
        await handle.sync();
      } finally { await handle.close(); }
      await this.assertVersion(previous.file);
      await rename(temporary, this.path);
      this.needsSync = true;
      await this.syncDirectory();
      this.needsSync = false;
      // Never associate a cached digest with a path stat taken after rename.
      // Re-seed from the replacement inode on the next read or write.
      this.index = undefined;
      return { lines: records.length, bytes };
    } finally { await rm(temporary, { force: true }); }
  }

  private async syncDirectory(): Promise<void> {
    const parent = await open(dirname(this.path), "r");
    try { await parent.sync(); } finally { await parent.close(); }
  }

  private enqueue<T>(work: () => Promise<T>): Promise<T> {
    const operation = this.writeTail.then(async () => {
      // A failed sync can still leave visible bytes. Never acknowledge them via a dedup hit.
      if (this.needsSync) {
        await syncPrivateFile(this.path);
        this.needsSync = false;
      }
      return work();
    });
    this.writeTail = operation.then(() => {}, () => { this.index = undefined; });
    return operation;
  }
}
