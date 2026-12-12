import { createHash, type Hash } from "node:crypto";
import type { BigIntStats } from "node:fs";
import { open, readFile, readdir, stat, unlink, type FileHandle } from "node:fs/promises";
import { join } from "node:path";
import { z } from "zod";
import { AgentActivitySchema, type AgentActivity } from "../domain/agent-activity.js";
import { RETIRED_BYTES, type ActivityDiskIndex, type ActivityLocation } from "./activity-disk-index.js";
import { writeAtomicPrivateFile, syncPrivateFile } from "./atomic-private-file.js";
import { openPrivateAppendFile } from "./private-files.js";

export const FRAME_LIMIT = 256 * 1024;
const number = z.number().int().nonnegative();
const hash = z.string().regex(/^[0-9a-f]{64}$/);
const segment = z.object({ id: number, last: number, bytes: number, hash });
const legacy = z.object({ sequence: number, dropped: number }).strict();
const manifest = legacy.extend({
  version: z.literal(2), through: number, active: number, sealed: z.array(segment),
  retiredBytes: number.multipleOf(RETIRED_BYTES), retiredHash: hash,
  torn: z.string().optional(), migrating: z.boolean().optional(),
});
type Manifest = z.infer<typeof manifest>;
type Segment = z.infer<typeof segment>;
const sha = () => createHash("sha256");
const checksum = (value: Hash) => value.copy().digest("hex");
const missing = (e: unknown) => (e as NodeJS.ErrnoException).code === "ENOENT";
const identity = (s: BigIntStats) => [s.dev, s.ino, s.ctimeNs, s.mtimeNs, s.size].join(":");
const stamp = async (path: string) => identity(await stat(path, { bigint: true }));
async function syncDirectory(directory: string): Promise<void> {
  const handle = await open(directory, "r");
  try { await handle.sync(); } finally { await handle.close(); }
}

async function* lines(file: FileHandle, size: number): AsyncGenerator<Buffer> {
  const buffer = Buffer.alloc(64 * 1024);
  let position = 0, partial = Buffer.alloc(0);
  while (position < size) {
    const { bytesRead } = await file.read(buffer, 0, Math.min(buffer.length, size - position), position);
    if (!bytesRead) throw new Error("ACTIVITY_JOURNAL_TRUNCATED");
    position += bytesRead;
    partial = Buffer.concat([partial, buffer.subarray(0, bytesRead)]);
    let newline: number;
    while ((newline = partial.indexOf(10)) >= 0) {
      if (newline >= FRAME_LIMIT) throw new Error("ACTIVITY_FRAME_LIMIT");
      yield partial.subarray(0, newline + 1);
      partial = partial.subarray(newline + 1);
    }
    if (partial.length > FRAME_LIMIT) throw new Error("ACTIVITY_FRAME_LIMIT");
  }
  if (partial.length) yield partial;
}

export interface Retirement {
  through: number;
  remove: number;
  rotate: boolean;
  bytes: number;
}

/** The fsynced manifest selects exactly one active tail, its sealed predecessors and a committed
 * prefix of the fingerprint log. A prepared file alone never advances loss or changes authority. */
export class ActivityJournal {
  private state!: Manifest;
  private activeHash = sha();
  private retiredHash = sha();
  private readonly stamps = new Map<number, string>();
  private readonly healthPath: string;
  private readonly retiredPath: string;
  private retiredStamp: string | undefined;
  private healthStamp: string | undefined;
  private readonly target: number;
  length = 0;
  sequence = 0;
  constructor(private readonly directory: string, cap: number) {
    this.healthPath = join(directory, "activity-health.json");
    this.retiredPath = join(directory, "activity-retired.bin");
    this.target = Math.max(1, Math.min(2 ** 20, Math.floor(cap / 64)));
  }
  private path(id: number): string {
    return join(this.directory, id === 0 ? "activity.jsonl" : `activity-segment-${id}.jsonl`);
  }
  get active(): number { return this.state.active; }
  get through(): number { return this.state.through; }
  get dropped(): number { return this.state.dropped; }
  get bytes(): number {
    return this.state.sealed.reduce((n, s) => n + s.bytes, this.length + this.state.retiredBytes);
  }
  get sealed(): readonly Segment[] { return this.state.sealed; }
  needsRotation(incoming: number): boolean { return !!this.length && this.length + incoming > this.target; }
  private async save(next: Manifest): Promise<void> {
    await this.checkManifest();
    await writeAtomicPrivateFile(this.healthPath, JSON.stringify(next));
    this.state = next;
    this.healthStamp = await stamp(this.healthPath);
  }
  private async checkManifest(): Promise<void> {
    if (this.healthStamp && this.healthStamp !== await stamp(this.healthPath)) {
      throw new Error("ACTIVITY_MANIFEST_CHANGED");
    }
  }
  private async check(id: number): Promise<void> {
    if (this.stamps.get(id) !== await stamp(this.path(id))) throw new Error("ACTIVITY_JOURNAL_CHANGED");
  }
  /** One identity check per segment on authority replay, never one open per projected row. */
  async verify(): Promise<void> {
    await this.checkManifest();
    await this.check(this.active);
    for (const segment of this.sealed) await this.check(segment.id);
    if (this.retiredStamp && this.retiredStamp !== await stamp(this.retiredPath)) {
      throw new Error("ACTIVITY_RETIREMENT_CONFLICT");
    }
  }

  async load(index: ActivityDiskIndex, captured: (record: Buffer) => void): Promise<void> {
    this.healthStamp = await stamp(this.healthPath).catch(e => { if (!missing(e)) throw e; return undefined; });
    const raw = await readFile(this.healthPath, "utf8").catch(e => { if (!missing(e)) throw e; });
    const parsed = raw ? JSON.parse(raw) : undefined;
    if (parsed?.version === 2) {
      this.state = manifest.parse(parsed);
    } else {
      // Missing metadata must never make live v2 files look like abandoned migration output.
      const names = await readdir(this.directory);
      if (names.some(name => /^activity-segment-\d+\.jsonl$/.test(name) ||
        name === "activity-retired.bin" || name === "activity-projection.json")) {
        throw new Error("ACTIVITY_MANIFEST_MISSING");
      }
      const initial = raw === undefined ? { sequence: 0, dropped: 0 } : legacy.parse(parsed);
      const file = await openPrivateAppendFile(this.path(0));
      try {
        await file.sync();
        const { size } = await file.stat();
        await this.save({ ...initial, version: 2, active: 0, sealed: [], through: size ? 0 : initial.sequence,
          retiredBytes: 0, retiredHash: checksum(this.retiredHash), migrating: size > this.target });
      } finally { await file.close(); }
    }
    if (this.through > this.state.sequence || this.sealed.some(s => s.last <= this.through)
        || (this.state.migrating && (this.active || this.sealed.length || this.through))) {
      throw new Error("ACTIVITY_MANIFEST_CONFLICT");
    }
    this.sequence = this.through;
    await this.restoreRetired(index, captured);
    let last = 0;
    const visit = (event: AgentActivity, id: number, offset: number, bytes: number) => {
      if (event.sequence <= last) throw new Error("ACTIVITY_JOURNAL_CONFLICT");
      last = event.sequence;
      if (last <= this.through) return;
      const record = index.add(event, id, offset, bytes);
      if (record) captured(record);
      this.sequence = last;
    };
    for (const sealed of this.sealed) {
      const data = await this.scan(sealed.id, false, visit);
      if (data.bytes !== sealed.bytes || checksum(data.digest) !== sealed.hash || last !== sealed.last) {
        throw new Error("ACTIVITY_SEGMENT_CONFLICT");
      }
    }
    const data = await this.scan(this.active, true, visit);
    this.length = data.bytes;
    this.activeHash = data.digest;
    if (this.sequence < this.state.sequence && this.through < this.state.sequence && !this.state.migrating) {
      throw new Error("ACTIVITY_JOURNAL_TRUNCATED");
    }
    this.sequence = Math.max(this.sequence, this.state.sequence);
    if (this.state.torn) await this.save({ ...this.state, torn: undefined });
    await this.checkManifest();
    await syncPrivateFile(this.path(this.active));
    await this.cleanup();
  }

  /** For a large v1 file, stage bounded chunks under their first sequence. Resume by validating
   * existing chunks. Only the atomic manifest rename switches readers off the original. */
  private async scan(id: number, active: boolean,
    visit: (event: AgentActivity, id: number, offset: number, bytes: number) => void) {
    const path = this.path(id), before = await stamp(path);
    const file = await open(path, active ? "r+" : "r");
    const migrate = active && this.state.migrating;
    let bytes = 0, last = 0, start = id, digest = sha(), torn: Buffer | undefined;
    const staged: Segment[] = [], parts: Buffer[] = [];
    const stage = async () => {
      const chunk = this.path(start), expected = checksum(digest);
      const existing = await readFile(chunk).catch(e => { if (!missing(e)) throw e; });
      if (!existing || sha().update(existing).digest("hex") !== expected) {
        await writeAtomicPrivateFile(chunk, Buffer.concat(parts).toString("utf8"));
      }
      this.stamps.set(start, await stamp(chunk));
      staged.push({ id: start, last, bytes, hash: expected });
      parts.length = 0;
    };
    try {
      const size = (await file.stat()).size;
      for await (const line of lines(file, size)) {
        if (line.at(-1) !== 10) { torn = line; break; }
        if (line.length === 1) {
          if (!migrate) { digest.update(line); bytes++; }
          continue;
        }
        const event = AgentActivitySchema.parse(JSON.parse(line.toString("utf8")));
        if (migrate && bytes && bytes + line.length > this.target) {
          await stage(); digest = sha(); bytes = 0;
        }
        if (migrate) {
          if (!bytes) start = event.sequence;
          parts.push(line);
        } else if (!last && id && event.sequence !== id) throw new Error("ACTIVITY_SEGMENT_CONFLICT");
        visit(event, start, bytes, line.length);
        digest.update(line); bytes += line.length; last = event.sequence;
      }
      if (before !== await stamp(path)) throw new Error("ACTIVITY_JOURNAL_CHANGED");
      if (torn) {
        if (!active) throw new Error("ACTIVITY_SEGMENT_CONFLICT");
        await this.preserveTail(file, size - torn.length, torn);
      }
      if (migrate && bytes) {
        const verified = torn ? await stamp(path) : before;
        await stage();
        staged.pop();
        if (verified !== await stamp(path)) throw new Error("ACTIVITY_JOURNAL_CHANGED");
        await this.save({ ...this.state, migrating: false, active: start, sealed: staged, sequence: this.sequence });
      } else {
        this.stamps.set(id, await stamp(path));
        if (migrate) await this.save({ ...this.state, migrating: false });
      }
      return { bytes, digest };
    } finally { await file.close(); }
  }

  private async preserveTail(file: FileHandle, offset: number, tail: Buffer): Promise<void> {
    const marker = `${this.active}-${offset}-${sha().update(tail).digest("hex")}`;
    const evidence = join(this.directory, `activity-torn-tail-${marker}.bin`);
    if (this.state.torn !== marker) {
      const saved = await open(evidence, "w", 0o600);
      try { await saved.writeFile(tail); await saved.sync(); } finally { await saved.close(); }
      await this.save({ ...this.state, dropped: this.dropped + 1, torn: marker });
    }
    await file.truncate(offset); await file.sync();
    await this.save({ ...this.state, torn: undefined });
  }

  private async restoreRetired(index: ActivityDiskIndex, captured: (record: Buffer) => void) {
    const file = await open(this.retiredPath, "r+").catch(e => { if (!missing(e)) throw e; });
    if (!file) {
      if (this.state.retiredBytes) throw new Error("ACTIVITY_RETIREMENT_MISSING");
      return;
    }
    try {
      const buffer = Buffer.alloc(64 * 1024);
      for (let offset = 0; offset < this.state.retiredBytes;) {
        const length = Math.min(buffer.length, this.state.retiredBytes - offset);
        const { bytesRead } = await file.read(buffer, 0, length, offset);
        if (bytesRead !== length) throw new Error("ACTIVITY_RETIREMENT_TRUNCATED");
        this.retiredHash.update(buffer.subarray(0, length));
        for (let i = 0; i < length; i += RETIRED_BYTES) {
          const record = buffer.subarray(i, i + RETIRED_BYTES);
          index.remember(record);
          if (record.subarray(32).some(Boolean)) captured(record);
        }
        offset += length;
      }
      if (checksum(this.retiredHash) !== this.state.retiredHash) throw new Error("ACTIVITY_RETIREMENT_CONFLICT");
      // A crash before publishing a tombstone may leave an uncommitted suffix.
      if ((await file.stat()).size > this.state.retiredBytes) {
        await file.truncate(this.state.retiredBytes); await file.sync();
      }
      this.retiredStamp = await stamp(this.retiredPath);
    } finally { await file.close(); }
  }

  private async cleanup(): Promise<void> {
    const live = new Set([this.active, ...this.sealed.map(s => s.id)]);
    for (const name of await readdir(this.directory)) {
      const id = name === "activity.jsonl" ? 0 : /^activity-segment-([1-9]\d*)\.jsonl$/.exec(name)?.[1];
      if (id === undefined || live.has(Number(id))) continue;
      if (Number(id) > this.through && (await stat(join(this.directory, name))).size > 0) {
        throw new Error("ACTIVITY_UNEXPECTED_SEGMENT");
      }
      await unlink(join(this.directory, name));
    }
    await syncDirectory(this.directory);
  }

  /** Publish keys and the exact dropped count in the same commit as the prefix cursor.
   * Directory entries for staged segments and ledger are synced before that commit. */
  async publish(through: number, dropped: number, rotate: boolean, records: Iterable<Buffer>): Promise<void> {
    await this.check(this.active);
    const sealed = [...this.sealed];
    let active = this.active;
    if (rotate) {
      sealed.push({ id: active, last: this.sequence, bytes: this.length, hash: checksum(this.activeHash) });
      active = this.sequence + 1;
      await writeAtomicPrivateFile(this.path(active), "");
      this.stamps.set(active, await stamp(this.path(active)));
    }
    const obsolete = sealed.filter(s => s.last <= through);
    for (const segment of obsolete) await this.check(segment.id);
    let retiredBytes = this.state.retiredBytes;
    let ledger: FileHandle | undefined;
    try {
      for (const batch of records) {
        if (!ledger) {
          if (this.retiredStamp && this.retiredStamp !== await stamp(this.retiredPath)) {
            throw new Error("ACTIVITY_RETIREMENT_CONFLICT");
          }
          ledger = await openPrivateAppendFile(this.retiredPath);
          if ((await ledger.stat()).size !== retiredBytes) throw new Error("ACTIVITY_RETIREMENT_CONFLICT");
        }
        await ledger.writeFile(batch);
        this.retiredHash.update(batch); retiredBytes += batch.length;
      }
      if (ledger) {
        await ledger.sync();
        if (!this.retiredStamp) await syncDirectory(this.directory);
        this.retiredStamp = await stamp(this.retiredPath);
      }
    } finally { await ledger?.close(); }
    await this.save({ ...this.state, sequence: this.sequence, dropped, through, active,
      sealed: sealed.filter(s => s.last > through), retiredBytes, retiredHash: checksum(this.retiredHash) });
    if (rotate) { this.length = 0; this.activeHash = sha(); }
    for (const segment of obsolete) {
      await unlink(this.path(segment.id));
      this.stamps.delete(segment.id);
    }
    if (obsolete.length) await syncDirectory(this.directory);
  }

  async append(line: Buffer): Promise<void> {
    const path = this.path(this.active);
    await this.checkManifest();
    await this.check(this.active);
    const handle = await openPrivateAppendFile(path);
    try {
      const before = await handle.stat({ bigint: true });
      if (identity(before) !== this.stamps.get(this.active) || Number(before.size) !== this.length) {
        throw new Error("ACTIVITY_JOURNAL_CHANGED");
      }
      await handle.writeFile(line);
      await handle.sync();
      const after = await handle.stat({ bigint: true });
      if (Number(after.size) !== this.length + line.length || identity(after) !== await stamp(path)) {
        throw new Error("ACTIVITY_JOURNAL_CHANGED");
      }
      this.stamps.set(this.active, identity(after));
    } finally { await handle.close(); }
    this.length += line.length;
    this.activeHash.update(line);
    this.sequence++;
  }

  /** Pages are serialized against prefix removal. Keep one descriptor per contiguous segment. */
  async read(locations: readonly ActivityLocation[]): Promise<AgentActivity[]> {
    const events: AgentActivity[] = [];
    let id: number | undefined, file: FileHandle | undefined;
    try {
      for (const location of locations) {
        if (location.segment !== id || !file) {
          await file?.close(); file = undefined;
          id = location.segment;
          file = await open(this.path(id), "r");
          if (this.stamps.get(id) !== await stamp(this.path(id))) {
            // An older reader may outlive a recorder restart. Its page is still valid after
            // an append only if every byte of its indexed prefix is unchanged.
            if (id !== this.active || (await file.stat()).size <= this.length) throw new Error("ACTIVITY_JOURNAL_CHANGED");
            const prefix = Buffer.alloc(this.length);
            const { bytesRead } = await file.read(prefix, 0, prefix.length, 0);
            if (bytesRead !== this.length || sha().update(prefix).digest("hex") !== checksum(this.activeHash)) {
              throw new Error("ACTIVITY_JOURNAL_CHANGED");
            }
          }
        }
        if (location.bytes > FRAME_LIMIT) throw new Error("ACTIVITY_FRAME_LIMIT");
        const buffer = Buffer.alloc(location.bytes);
        const { bytesRead } = await file.read(buffer, 0, buffer.length, location.offset);
        if (bytesRead !== buffer.length) throw new Error("ACTIVITY_JOURNAL_TRUNCATED");
        const event = AgentActivitySchema.parse(JSON.parse(buffer.toString("utf8")));
        if (event.sequence !== location.sequence) throw new Error("ACTIVITY_INDEX_CONFLICT");
        events.push(event);
      }
      return events;
    } finally { await file?.close(); }
  }
}
