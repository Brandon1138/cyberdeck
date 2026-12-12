import { createHash } from "node:crypto";
import { unlinkSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { AgentActivitySchema, type ActivityInput, type AgentActivity } from "../domain/agent-activity.js";

export interface ActivityLocation {
  sequence: number; segment: number; offset: number; bytes: number; observed: number; run: string;
  frameHash: Uint8Array;
}
const uuidBlob = (id: string): Buffer => Buffer.from(id.replaceAll("-", ""), "hex");
const uuidText = (blob: Uint8Array): string => {
  const h = Buffer.from(blob).toString("hex");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
};
const row = (record: Record<string, unknown>): ActivityLocation => ({
  sequence: Number(record.sequence), segment: Number(record.segment), offset: Number(record.offset),
  bytes: Number(record.bytes), observed: Number(record.observed), run: uuidText(record.run as Uint8Array),
  frameHash: record.frameHash as Uint8Array,
});
const digest = (key: string | Buffer) => createHash("sha256").update(key).digest();
export const RETIRED_BYTES = 64;
// Schema parsing fixes field order for both stored and replayed events. Only the local
// sequence and observation time may differ. Keep the key stable across proof versions so
// an older, weaker retired proof conflicts instead of resurrecting immutable evidence.
function attribution(event: AgentActivity): Buffer {
  const { sequence, observedAt, ...fields } = event;
  return digest(JSON.stringify([2, fields]));
}
export function gapRecord(key: string): Buffer {
  return Buffer.concat([digest(`missing-session:${key}`), Buffer.alloc(32)]);
}

/** Disposable location and fingerprint index. The journal and committed retirement log are the
 * authority. Rebuild in one transaction on every open, including after an uncertain append. */
export class ActivityDiskIndex {
  private readonly db: DatabaseSync;
  private readonly insert;
  private readonly retire;
  private readonly find;
  private readonly retired;
  private readonly size;
  constructor(path: string) {
    for (const stale of [path, `${path}-journal`, `${path}-wal`, `${path}-shm`]) {
      try { unlinkSync(stale); } catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error; }
    }
    this.db = new DatabaseSync(path);
    // Rollback stays available for capacity probes. No durable state depends on an index fsync.
    this.db.exec(`PRAGMA page_size=1024; PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
      PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF;
      CREATE TABLE activity(sequence INTEGER PRIMARY KEY, source BLOB UNIQUE NOT NULL, run BLOB NOT NULL,
        segment INTEGER NOT NULL, offset INTEGER NOT NULL, bytes INTEGER NOT NULL, observed REAL NOT NULL,
        session BLOB NOT NULL, proof BLOB, frameHash BLOB NOT NULL);
      CREATE INDEX activity_run ON activity(run, sequence);
      CREATE INDEX activity_session ON activity(session, sequence);
      CREATE TABLE retired(source BLOB PRIMARY KEY, proof BLOB NOT NULL) WITHOUT ROWID;`);
    this.insert = this.db.prepare("INSERT INTO activity VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
    this.retire = this.db.prepare("INSERT INTO retired VALUES (?, ?)");
    this.find = this.db.prepare("SELECT * FROM activity WHERE source=?");
    this.retired = this.db.prepare("SELECT proof FROM retired WHERE source=?");
    this.size = this.db.prepare("PRAGMA page_count");
  }
  begin(): void { this.db.exec("BEGIN"); }
  commit(): void { this.db.exec("COMMIT"); }
  rollback(): void {
    try { this.db.exec("ROLLBACK"); } catch { /* preserve original failure */ }
  }
  add(event: AgentActivity, segment: number, offset: number, line: Buffer): Buffer | undefined {
    const source = digest(event.sourceKey);
    const proof = event.sourceKey.startsWith("coordination:") ? attribution(event) : null;
    if (proof && this.retired.get(source)) throw new Error("ACTIVITY_JOURNAL_CONFLICT");
    this.insert.run(event.sequence, source, uuidBlob(event.runId), segment, offset, line.length,
      Date.parse(event.observedAt), uuidBlob(event.sessionId), proof, digest(line));
    return proof ? Buffer.concat([source, proof]) : undefined;
  }
  /** Projection hits need only the proof, never a payload read or a new observation. */
  source(input: ActivityInput): ActivityLocation | "retired" | undefined {
    const key = digest(input.sourceKey);
    const found = this.find.get(key);
    if (!input.sourceKey.startsWith("coordination:")) return found ? row(found) : undefined;
    const match = found ?? this.retired.get(key);
    if (!match) return undefined;
    const proof = attribution(AgentActivitySchema.parse({ ...input, sequence: 1 }));
    if (!proof.equals(match.proof as Uint8Array)) throw new Error("ACTIVITY_ATTRIBUTION_CONFLICT");
    return found ? row(found) : "retired";
  }
  hasGap(record: Buffer): boolean { return !!this.retired.get(record.subarray(0, 32)); }
  remember(record: Buffer): void { this.retire.run(record.subarray(0, 32), record.subarray(32)); }
  page(run: string, after: number, limit: number): ActivityLocation[] {
    return this.db.prepare("SELECT * FROM activity WHERE run=? AND sequence>? ORDER BY sequence LIMIT ?")
      .all(uuidBlob(run), after, limit).map(row);
  }
  sessionPage(session: string, after: number, limit: number): ActivityLocation[] {
    return this.db.prepare("SELECT * FROM activity WHERE session=? AND sequence>? ORDER BY sequence LIMIT ?")
      .all(uuidBlob(session), after, limit).map(row);
  }
  oldestObserved(): number {
    return Number(this.db.prepare("SELECT observed FROM activity ORDER BY sequence LIMIT 1").get()?.observed ?? Infinity);
  }
  oldest(after: number, limit: number) {
    return this.db.prepare("SELECT * FROM activity WHERE sequence>? ORDER BY sequence LIMIT ?").all(after, limit)
      .map(record => ({ ...row(record), coordination: record.proof !== null }));
  }
  prepareRetirement(through: number): void {
    this.db.prepare(`INSERT INTO retired SELECT source, proof FROM activity
      WHERE sequence<=? AND proof IS NOT NULL`).run(through);
  }
  *records(through: number): Generator<Buffer> {
    let after = 0;
    for (;;) {
      const records = this.db.prepare(`SELECT sequence, source, proof FROM activity
        WHERE sequence>? AND sequence<=? AND proof IS NOT NULL ORDER BY sequence LIMIT 1000`).all(after, through);
      if (!records.length) break;
      const batch = Buffer.alloc(records.length * RETIRED_BYTES);
      let offset = 0;
      for (const entry of records) {
        const source = entry.source as Uint8Array, proof = entry.proof as Uint8Array;
        batch.set(source, offset); batch.set(proof, offset + 32);
        offset += RETIRED_BYTES;
        after = Number(entry.sequence);
      }
      yield batch;
    }
  }
  removePrefix(through: number): void {
    this.db.prepare("DELETE FROM activity WHERE sequence<=?").run(through);
  }
  count(): number { return Number(this.db.prepare("SELECT count(*) AS count FROM activity").get()!.count); }
  /** Includes freelist pages. SQLite reuses these, no global offset rewrite or hot-path VACUUM. */
  bytes(): number { return Number(this.size.get()!.page_count) * 1024; }
  close(): void { this.db.close(); }
}
