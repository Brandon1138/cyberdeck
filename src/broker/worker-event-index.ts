import type { StoredWorkerEvent, WorkerEvent } from "../domain/worker-coordination.js";
import { EventOrder, mergeEventOrders, type EventEntry } from "./worker-event-order.js";

export interface EventProjectionFilter {
  workerIds?: string[];
  taskId?: string;
  waveId?: string;
  severities?: WorkerEvent["severity"][];
  kinds?: WorkerEvent["kind"][];
  intervention?: "unresolved" | "resolved" | "any";
}

export interface EventProjection {
  events: StoredWorkerEvent[];
  nextCursor: number;
  hasMore: boolean;
}

export interface WorkerEventSummary {
  unresolvedCount: number;
  lastOrdinal: number;
}

function isPinned(event: StoredWorkerEvent): boolean {
  return event.kind === "EXCEPTION"
    || event.kind === "DECISION_REQUEST"
    || event.interventionRequired;
}

function matches(event: StoredWorkerEvent, filter?: EventProjectionFilter): boolean {
  if (filter?.taskId !== undefined && event.taskId !== filter.taskId) return false;
  if (filter?.waveId !== undefined && event.waveId !== filter.waveId) return false;
  if (filter?.severities !== undefined && !filter.severities.includes(event.severity)) return false;
  if (filter?.kinds !== undefined && !filter.kinds.includes(event.kind)) return false;
  switch (filter?.intervention) {
    case "any": return true;
    case "resolved": return event.state !== "active" && isPinned(event);
    case "unresolved": return event.state === "active" && isPinned(event);
    default: return event.state === "active";
  }
}

// Stored events contain only JSON data. Freeze the detached copy, never the caller's controller.
function freezeSnapshot<T extends object>(value: T): Readonly<T> {
  for (const child of Object.values(value)) {
    if (typeof child === "object" && child !== null) freezeSnapshot(child);
  }
  return Object.freeze(value);
}

class WorkerHistory {
  readonly all = new EventOrder();
  readonly active = new EventOrder();
  unresolvedCount = 0;
  maxSequence = 0;
  private readonly received: number[] = [];

  constructor(private readonly rateLimit: number) {}

  add(entry: EventEntry, newSubmission: boolean): void {
    this.all.add(entry);
    if (entry.event.state === "active") {
      this.active.add(entry);
      if (isPinned(entry.event)) this.unresolvedCount++;
    }
    if (newSubmission) this.includeSubmission(entry.event);
  }

  remove(entry: EventEntry, removeSubmission: boolean): void {
    this.all.remove(entry);
    if (entry.event.state === "active") {
      this.active.remove(entry);
      if (isPinned(entry.event)) this.unresolvedCount--;
    }
    if (removeSubmission) {
      // Only a replaced identity in replay can change submission fields. Ordinary moves
      // (resolution, eviction, supersession) leave the sequence and rate samples untouched.
      this.maxSequence = 0;
      this.received.length = 0;
      for (const current of this.all.after(0)) this.includeSubmission(current.event);
    }
  }

  private includeSubmission(event: StoredWorkerEvent): void {
    this.maxSequence = Math.max(this.maxSequence, event.sequence);
    // At least N timestamps exceed a floor iff the Nth newest exceeds it. Keep only those
    // N timestamps, including ties and inactive events, even across clock rollback and replay.
    const time = Date.parse(event.receivedAt);
    if (this.rateLimit <= 0 || !Number.isFinite(time)) return;
    if (this.received.length === this.rateLimit && time <= this.received[0]!) return;
    let position = this.received.length;
    while (position > 0 && this.received[position - 1]! > time) position--;
    if (position === this.received.length) this.received.push(time);
    else this.received.splice(position, 0, time);
    if (this.received.length > this.rateLimit) this.received.shift();
  }

  rateLimited(floor: number): boolean {
    return this.received.length === this.rateLimit && this.received[0]! > floor;
  }
}

/** Derived exclusively from replayed or durably appended event versions. */
export class WorkerEventIndex {
  private readonly byId = new Map<string, EventEntry>();
  private readonly workers = new Map<string, WorkerHistory>();
  private readonly global = new EventOrder();

  constructor(private readonly rateLimit: number) {}

  get(eventId: string): StoredWorkerEvent | undefined {
    return this.byId.get(eventId)?.event;
  }

  snapshot(eventId: string): Readonly<StoredWorkerEvent> | undefined {
    const event = this.get(eventId);
    return event === undefined ? undefined : freezeSnapshot(structuredClone(event));
  }

  summary(workerId: string): WorkerEventSummary {
    const state = this.workers.get(workerId);
    return { unresolvedCount: state?.unresolvedCount ?? 0, lastOrdinal: state?.all.lastOrdinal ?? 0 };
  }

  nextSequence(workerId: string): number {
    return (this.workers.get(workerId)?.maxSequence ?? 0) + 1;
  }

  rateLimited(workerId: string, floor: number): boolean {
    return this.rateLimit <= 0 || this.workers.get(workerId)?.rateLimited(floor) === true;
  }

  activeCount(workerId: string): number {
    return this.workers.get(workerId)?.active.size ?? 0;
  }

  latestProgress(workerId: string): StoredWorkerEvent | undefined {
    let latest: EventEntry | undefined;
    for (const entry of this.workers.get(workerId)?.active.after(0) ?? []) {
      if (entry.event.kind !== "PROGRESS") continue;
      if (latest === undefined || entry.event.sequence > latest.event.sequence
        || (entry.event.sequence === latest.event.sequence && entry.insertion < latest.insertion)) {
        latest = entry;
      }
    }
    return latest?.event;
  }

  oldestEvictable(workerId: string): StoredWorkerEvent | undefined {
    for (const { event } of this.workers.get(workerId)?.active.after(0) ?? []) {
      if (!isPinned(event)) return event;
    }
  }

  recordEvent(event: StoredWorkerEvent): void {
    const previous = this.byId.get(event.eventId);
    const newSubmission = previous === undefined || previous.event.workerId !== event.workerId
      || previous.event.sequence !== event.sequence || previous.event.receivedAt !== event.receivedAt;
    if (previous !== undefined) {
      this.global.remove(previous);
      this.workers.get(previous.event.workerId)!.remove(previous, newSubmission);
    }
    const entry = { event, insertion: previous?.insertion ?? this.byId.size };
    this.byId.set(event.eventId, entry);
    this.global.add(entry);
    let worker = this.workers.get(event.workerId);
    if (worker === undefined) {
      worker = new WorkerHistory(Math.ceil(this.rateLimit));
      this.workers.set(event.workerId, worker);
    }
    worker.add(entry, newSubmission);
  }

  project(cursor: number, limit: number, filter?: EventProjectionFilter): EventProjection {
    const events: StoredWorkerEvent[] = [];
    for (const { event } of this.candidates(cursor, filter)) {
      if (!matches(event, filter)) continue;
      if (events.length === limit) return { events, nextCursor: events.at(-1)!.ordinal, hasMore: true };
      // The public page is mutable. Its scalar keys must not be able to reorder an index.
      events.push({ ...event });
    }
    // A drained page advances over non-matching workers too. Never expose a reserved but
    // uncommitted ordinal, or rewind a caller whose cursor is already ahead of the journal.
    const last = this.global.lastOrdinal;
    return { events, nextCursor: last !== undefined && last > cursor ? last : cursor, hasMore: false };
  }

  private candidates(cursor: number, filter?: EventProjectionFilter): Generator<EventEntry> {
    if (filter?.workerIds === undefined) return this.global.after(cursor);
    const activeOnly = filter.intervention === undefined || filter.intervention === "unresolved";
    const orders: EventOrder[] = [];
    for (const id of new Set(filter.workerIds)) {
      const worker = this.workers.get(id);
      if (worker === undefined || (filter.intervention === "unresolved" && !worker.unresolvedCount)) continue;
      const order = activeOnly ? worker.active : worker.all;
      if ((order.lastOrdinal ?? 0) > cursor) orders.push(order);
    }
    return mergeEventOrders(orders, cursor);
  }
}
