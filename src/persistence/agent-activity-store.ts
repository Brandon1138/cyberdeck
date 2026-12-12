import { z } from "zod";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { ActivityDiskIndex, gapRecord, RETIRED_BYTES } from "./activity-disk-index.js";
import { ActivityJournal, FRAME_LIMIT, type Retirement } from "./activity-journal.js";
import { writeAtomicPrivateFile } from "./atomic-private-file.js";
import { AgentActivitySchema, type ActivityInput, type AgentActivity } from "../domain/agent-activity.js";
import type { AgentActivityPort } from "../orchestration/agent-activity-port.js";
import type { ActivityWrite, ProjectionRecorder } from "../orchestration/activity-sink.js";
import { ensurePrivateDirectory } from "./private-files.js";

export interface ActivityRetention { maxBytes: number; maxAgeMs: number; now?: () => number }
const projection = z.object({ prefix: z.string(), count: z.number().int().nonnegative(), hash: z.string() });

/** Host-only recorder. All journal, index and projection operations share one serialization queue. */
export class AgentActivityStore implements ProjectionRecorder {
  private index!: ActivityDiskIndex;
  private journal!: ActivityJournal;
  private readonly pins = new Set<string>();
  private dropped = 0;
  private retained = 0;
  private poisoned = false;
  private pendingGap = false;
  private tail: Promise<void> = Promise.resolve();
  private captureHash = createHash("sha256");
  private captures = 0;
  private prefix: string | undefined;
  private generation = 0;
  private get projectionPath(): string { return join(this.directory, "activity-projection.json"); }
  private constructor(private readonly directory: string, private readonly retention: ActivityRetention) {}
  static async open(directory: string, retention: ActivityRetention = { maxBytes: 2 * 1024 ** 3, maxAgeMs: 30 * 86400000 }): Promise<AgentActivityStore> {
    if (!Number.isSafeInteger(retention.maxBytes) || retention.maxBytes < 1024 || !Number.isFinite(retention.maxAgeMs) || retention.maxAgeMs < 1) {
      throw new Error("ACTIVITY_RETENTION_INVALID");
    }
    await ensurePrivateDirectory(directory);
    const store = new AgentActivityStore(directory, retention);
    await store.load();
    return store;
  }
  private async load(): Promise<void> {
    const index = new ActivityDiskIndex(join(this.directory, "activity-index.sqlite"));
    const journal = new ActivityJournal(this.directory, this.retention.maxBytes);
    try {
      const pins = await readFile(join(this.directory, "activity-pins.json"), "utf8")
        .catch((e: NodeJS.ErrnoException) => { if (e.code !== "ENOENT") throw e; return "[]"; });
      const parsed = z.array(z.uuid()).max(1024).parse(JSON.parse(pins));
      // The watermark is a hint. Recompute the capture chain through its boundary from retired
      // proofs followed by retained frames. A replaced journal or stale hint forces reconciliation.
      const saved = await readFile(this.projectionPath, "utf8")
        .then(body => projection.parse(JSON.parse(body))).catch(() => undefined);
      const digest = createHash("sha256");
      let count = 0, prefix: string | undefined;
      const validate = () => {
        if (saved && count === saved.count && digest.copy().digest("hex") === saved.hash) prefix = saved.prefix;
      };
      validate();
      index.begin();
      await journal.load(index, record => { digest.update(record); count++; validate(); });
      index.commit();
      this.index?.close();
      this.index = index; this.journal = journal; this.retained = index.count();
      this.pins.clear();
      for (const run of parsed) this.pins.add(run);
      this.captureHash = digest; this.captures = count; this.prefix = prefix;
      this.dropped = Math.max(this.dropped, journal.dropped);
      this.pendingGap ||= journal.pendingGap;
      this.generation++;
    } catch (error) {
      index.rollback(); index.close(); throw error;
    }
  }
  private async recover(): Promise<void> {
    if (!this.poisoned) return;
    try {
      await this.load();
      if (this.dropped > this.journal.dropped) {
        await this.journal.publish(this.journal.through, this.dropped, false, []);
      }
      this.poisoned = false;
    } catch { throw new Error("ACTIVITY_STORE_UNCERTAIN"); }
  }
  private serialize<T>(work: () => Promise<T>): Promise<T> {
    const operation = this.tail.then(async () => { await this.recover(); return work(); });
    this.tail = operation.then(() => {}, () => {});
    return operation;
  }
  restoreProjection() {
    return this.serialize(async () => {
      try { await this.journal.verify(); }
      catch { this.poisoned = true; await this.recover(); }
      return { prefix: this.pendingGap ? undefined : this.prefix, generation: this.generation };
    });
  }
  saveProjection(prefix: string, generation: number): Promise<boolean> {
    return this.serialize(async () => {
      // Another queued operation may have rebuilt the capture chain after we skipped a prefix.
      if (generation !== this.generation) return false;
      try { await this.journal.verify(); }
      catch { this.poisoned = true; return false; }
      if (prefix === this.prefix && !this.pendingGap) return true;
      await writeAtomicPrivateFile(this.projectionPath, JSON.stringify({
        prefix, count: this.captures, hash: this.captureHash.copy().digest("hex"),
      }));
      this.prefix = prefix;
      if (this.pendingGap) {
        await this.journal.setPendingGap(false);
        this.pendingGap = false;
      }
      return true;
    });
  }
  async append(input: ActivityInput): Promise<AgentActivity> {
    return (await this.capture(input, false)).event!;
  }
  capture(input: ActivityInput, skipExisting: boolean): Promise<ActivityWrite> {
    return this.serialize(async () => {
      try {
        const location = this.index.source(input);
        if (location) {
          if (skipExisting && input.sourceKey.startsWith("coordination:")) return { inserted: false };
          if (location === "retired") throw new Error("ACTIVITY_SOURCE_RETIRED");
          const existing = (await this.journal.read([location]))[0]!;
          if (existing.sourceKey !== input.sourceKey || existing.sessionId !== input.sessionId ||
              existing.instructionId !== input.instructionId || existing.kind !== input.kind || existing.sourceHash !== input.sourceHash) {
            throw new Error("ACTIVITY_ATTRIBUTION_CONFLICT");
          }
          return { inserted: false, event: existing };
        }
        const event = AgentActivitySchema.parse({ ...input, sequence: this.journal.sequence + 1 });
        const line = Buffer.from(`${JSON.stringify(event)}\n`);
        if (line.length > FRAME_LIMIT) throw new Error("ACTIVITY_FRAME_LIMIT");
        await this.insert(event, line);
        return { inserted: true, event };
      } catch (error) {
        this.dropped = Math.max(this.dropped, this.journal.dropped) + 1;
        throw error;
      }
    });
  }

  /** Probe the actual page count in the same transaction that will install this location.
   * Roll back and plan more space on a page split, before committing any prefix removal. */
  private async insert(event: AgentActivity, line: Buffer): Promise<void> {
    const journal = this.journal, index = this.index;
    let reserve = index.bytes();
    for (;;) {
      const plan = this.plan(line.length, reserve);
      let writing = false;
      index.begin();
      try {
        if (plan.remove) index.prepareRetirement(plan.through);
        const record = index.add(event, plan.rotate ? event.sequence : journal.active,
          plan.rotate ? 0 : journal.length, line);
        const size = index.bytes();
        if (size + plan.bytes + line.length > this.retention.maxBytes) {
          index.rollback();
          reserve = size;
          continue;
        }
        writing = true;
        if (plan.remove || plan.rotate) {
          await journal.publish(plan.through, this.dropped + plan.remove, plan.rotate, plan.remove ? index.records(plan.through) : []);
          if (plan.remove) index.removePrefix(plan.through);
          this.dropped = journal.dropped;
        }
        await journal.append(line);
        index.commit();
        this.retained += 1 - plan.remove;
        if (record) { this.captureHash.update(record); this.captures++; }
        return;
      } catch (error) {
        this.poisoned = writing;
        index.rollback();
        throw error;
      }
    }
  }

  /** Age expires an exact logical prefix. Physical space is returned only at a segment boundary.
   * Do not pass a pin, or expire part of a live segment merely to obtain byte headroom. */
  private plan(incoming: number, indexBytes: number): Retirement {
    if (incoming > this.retention.maxBytes) throw new Error("ACTIVITY_EVENT_TOO_LARGE");
    const journal = this.journal;
    const cutoff = (this.retention.now?.() ?? Date.now()) - this.retention.maxAgeMs;
    const cap = this.retention.maxBytes - incoming - indexBytes;
    const plan = { through: journal.through, remove: 0, rotate: journal.needsRotation(incoming), bytes: journal.bytes };
    if (plan.bytes <= cap && this.index.oldestObserved() >= cutoff) return plan;
    let segment = 0;
    for (;;) {
      const page = this.index.oldest(plan.through, plan.remove ? 1000 : 2);
      if (!page.length) break;
      for (const location of page) {
        if (this.pins.has(location.run) || (location.observed >= cutoff && plan.bytes <= cap)) {
          if (plan.bytes > cap) throw new Error("ACTIVITY_PINNED_CAPACITY");
          return plan;
        }
        plan.remove++; plan.through = location.sequence;
        if (location.coordination) plan.bytes += RETIRED_BYTES;
        const sealed = journal.sealed[segment];
        if (sealed && sealed.last === location.sequence) {
          plan.bytes -= sealed.bytes;
          segment++;
        } else if (location.sequence === journal.sequence) {
          plan.bytes -= journal.length;
          plan.rotate = true;
        }
      }
    }
    if (plan.bytes > cap) throw new Error("ACTIVITY_PINNED_CAPACITY");
    return plan;
  }

  async read(runId: string, afterSequence = 0, limit = 100): Promise<AgentActivity[]> {
    return this.readPage(() => this.index.page(runId, afterSequence, limit), afterSequence, limit);
  }
  async readSession(sessionId: string, afterSequence = 0, limit = 100): Promise<AgentActivity[]> {
    return this.readPage(() => this.index.sessionPage(sessionId, afterSequence, limit), afterSequence, limit);
  }
  private readPage(locations: () => ReturnType<ActivityDiskIndex["page"]>, afterSequence: number, limit: number): Promise<AgentActivity[]> {
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > 1000) throw new Error("ACTIVITY_READ_LIMIT");
    if (!Number.isSafeInteger(afterSequence) || afterSequence < 0) throw new Error("ACTIVITY_READ_CURSOR");
    return this.serialize(() => this.journal.read(locations()));
  }
  health() {
    return { degraded: this.dropped > 0 || this.pendingGap || this.poisoned, dropped: this.dropped, retained: this.retained,
      journalBytes: this.journal.bytes, indexBytes: this.index.bytes(), capBytes: this.retention.maxBytes,
      pinned: this.pins.size, uncertain: this.poisoned, pendingGap: this.pendingGap };
  }
  noteGap(source?: string): Promise<void> {
    return this.serialize(async () => {
      const gap = source ? gapRecord(source) : undefined;
      if (gap && this.index.hasGap(gap)) return;
      let writing = false;
      this.index.begin();
      try {
        if (gap) {
          this.index.remember(gap);
          if (this.index.bytes() + this.journal.bytes + gap.length > this.retention.maxBytes) {
            throw new Error("ACTIVITY_PINNED_CAPACITY");
          }
        }
        writing = true;
        await this.journal.publish(this.journal.through, this.dropped + 1, false, gap ? [gap] : []);
        this.index.commit();
        this.dropped = this.journal.dropped;
      } catch (error) {
        this.index.rollback();
        this.poisoned = writing;
        // A refused gap has no committed key yet. Keep it visible without counting
        // retries as separate losses. Only a complete, current replay clears the flag.
        this.pendingGap = true;
        this.generation++;
        try {
          await this.recover();
          await this.journal.setPendingGap(true);
        } catch { this.poisoned = true; }
        throw error;
      }
    });
  }
  pin(runId: string, pinned: boolean): Promise<void> {
    return this.serialize(async () => {
      z.uuid().parse(runId);
      const next = new Set(this.pins);
      if (pinned) next.add(runId); else next.delete(runId);
      if (next.size > 1024) throw new Error("ACTIVITY_PIN_LIMIT");
      await writeAtomicPrivateFile(join(this.directory, "activity-pins.json"), JSON.stringify([...next]));
      this.pins.clear(); for (const run of next) this.pins.add(run);
    });
  }
  async close(): Promise<void> { await this.tail; this.index.close(); }
}

/** Ordinary operation remains available with a visibly unavailable local recorder. */
export async function openActivityRecorder(directory: string): Promise<AgentActivityPort> {
  try { return await AgentActivityStore.open(directory); }
  catch {
    let dropped = 1;
    return { append: async () => { dropped += 1; throw new Error("ACTIVITY_CAPTURE_UNAVAILABLE"); },
      noteGap: async () => { dropped++; },
      read: async () => [], health: () => ({ degraded: true, dropped, retained: 0, uncertain: true }) };
  }
}
