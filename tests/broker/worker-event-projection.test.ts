import { deepStrictEqual } from "node:assert";
import { describe, expect, it } from "vitest";
import {
  WorkerCoordinationService, type EventProjectionFilter, type EventProjection,
} from "../../src/broker/worker-coordination.js";
import type { StoredWorkerEvent } from "../../src/domain/worker-coordination.js";
import { controller, registerWorker, submit, workerEvent } from "../integration/worker-coordination-harness.js";

const MAX_PAGE = 37;
const NOW = "2026-07-27T10:00:00.000Z";
const workers = Array.from({ length: 19 }, (_, i) =>
  `00000000-0000-4000-8000-${String(i).padStart(12, "0")}`);

// Independent oracle from the pre-index service. Map.set preserves first insertion order
// when a later transaction moves an id. The final cursor includes unmatched candidates.
function original(
  byId: Map<string, StoredWorkerEvent>, cursor: number, requested: number, filter?: EventProjectionFilter,
): EventProjection {
  const limit = Math.min(Math.max(requested, 1), MAX_PAGE);
  const candidates = [...byId.values()].filter((event) => event.ordinal > cursor)
    .sort((left, right) => left.ordinal - right.ordinal);
  const matches = candidates
    .filter((event) => filter?.workerIds === undefined || filter.workerIds.includes(event.workerId))
    .filter((event) => filter?.taskId === undefined || event.taskId === filter.taskId)
    .filter((event) => filter?.waveId === undefined || event.waveId === filter.waveId)
    .filter((event) => filter?.severities === undefined || filter.severities.includes(event.severity))
    .filter((event) => filter?.kinds === undefined || filter.kinds.includes(event.kind))
    .filter((event) => {
      if (filter?.intervention === "any") return true;
      const pinned = event.kind === "EXCEPTION" || event.kind === "DECISION_REQUEST" || event.interventionRequired;
      const unresolved = pinned && event.state === "active";
      if (filter?.intervention === "resolved") return pinned && !unresolved;
      if (filter?.intervention === "unresolved") return unresolved;
      return event.state === "active";
    });
  const page = matches.slice(0, limit);
  const hasMore = matches.length > page.length;
  return { events: page, hasMore, nextCursor: hasMore ? page.at(-1)!.ordinal : candidates.at(-1)?.ordinal ?? cursor };
}

function randomHistory(seed: number) {
  function random(n: number) {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    return Math.floor((seed / 2 ** 32) * n);
  }
  const pick = <T>(values: readonly T[]): T => values[random(values.length)]!;
  const events: StoredWorkerEvent[] = [];
  let ordinal = 0;
  for (let i = 0; i < 1_200; i++) {
    // One large worker spans multiple blocks. Smaller ones exercise k-way sparse merging.
    const workerId = i % 3 === 0 ? workers[0]! : pick(workers);
    events.push({
      eventId: `event-${i}`, workerId, ordinal: ordinal += 1 + random(11), sequence: i + 1,
      schemaVersion: 1, controllerLeaseVersion: 1, taskId: `task-${random(4)}`,
      ...(i % 5 === 0 ? {} : { waveId: `wave-${random(3)}` }),
      kind: pick(["PROGRESS", "EXCEPTION", "CHECKPOINT", "RISK", "DECISION_REQUEST"] as const),
      severity: pick(["info", "warning", "error", "critical"] as const),
      interventionRequired: random(10) === 0, summary: "report", changedAssumptions: [], evidenceRefs: [],
      continuation: "continuing", timestamp: NOW, receivedAt: NOW, submissionHash: "0".repeat(64),
      state: "active",
    });
  }
  // Also exercise repositories returning current versions outside ordinal order.
  for (let i = events.length - 1; i > 0; i--) {
    const j = random(i + 1);
    [events[i], events[j]] = [events[j]!, events[i]!];
  }
  for (let i = 0; i < 850; i++) {
    const prior = pick(events);
    events.push({
      ...prior, ordinal: ordinal += 1 + random(19),
      state: pick(["closed", "answered", "superseded", "acknowledged"] as const),
    });
  }
  return events;
}

async function fixture(events: StoredWorkerEvent[]) {
  const byId = new Map(events.map((event) => [event.eventId, event]));
  const service = new WorkerCoordinationService({
    now: () => NOW, maxProjectionPageSize: MAX_PAGE,
    store: {
      load: async () => ({ subjects: [], events, checkpoints: [], audits: [], liveness: [], handoffs: [], receipts: [] }),
      append: async (transaction) => {
        for (const event of transaction.events ?? []) byId.set(event.eventId, event);
      },
    },
  });
  await service.initialize();
  function comparePages(filter: EventProjectionFilter, limit: number, cursor = 0) {
    for (;;) {
      const expected = original(byId, cursor, limit, filter);
      const actual = service.projectEvents({ cursor, limit, filter });
      deepStrictEqual(actual, expected);
      if (!expected.hasMore) break;
      cursor = expected.nextCursor;
    }
  }
  return { service, byId, comparePages };
}

describe("worker event projection differential", () => {
  it("seeks a late page and accepts another worker's report without walking the history", async () => {
    let reads = 0;
    const sample = randomHistory(1)[0]!;
    const events = Array.from({ length: 4_096 }, (_, index) => ({
      ...sample, eventId: `row-${index}`, sequence: index + 1, state: "active" as const,
      get ordinal() { reads++; return index + 1; },
      get workerId() { reads++; return workers[0]!; },
    }));
    const { service } = await fixture(events);
    const actor = controller("owner");
    const worker = await registerWorker(service, { controller: actor, workerId: workers[1]! });
    reads = 0;
    expect(service.projectEvents({ cursor: 4_090, limit: 2 })).toMatchObject({
      nextCursor: 4_092, hasMore: true,
    });
    expect(service.projectEvents({ filter: { workerIds: [worker.workerId] } }))
      .toEqual({ events: [], nextCursor: 4_096, hasMore: false });
    const report = workerEvent(worker, worker.version!, 1);
    expect((await submit(service, actor, worker.token!, report)).code).toBe("accepted");
    expect(service.projectEvents({ filter: { workerIds: [worker.workerId] } }).events)
      .toMatchObject([{ ordinal: 4_097, eventId: report.eventId }]);
    // Allow headroom for block/position comparisons while catching any full traversal.
    expect(reads).toBeLessThan(100);
  });

  it("keeps indexed fields private when a caller changes a projected row", async () => {
    const event = randomHistory(4)[0]!;
    const { service } = await fixture([event]);
    const page = service.projectEvents();
    Object.assign(page.events[0]!, { ordinal: 500_000, state: "closed", sequence: 999_999, workerId: "foreign" });
    expect(service.projectEvents({ filter: { workerIds: [event.workerId] } })).toEqual({
      events: [event], nextCursor: event.ordinal, hasMore: false,
    });
    expect(service.nextSequence(event.workerId)).toBe(event.sequence + 1);
  });

  it.each([42, 5319, 98021])("agrees page by page through sparse replay and committed moves, seed %i", async (seed) => {
    const { service, byId, comparePages } = await fixture(randomHistory(seed));
    const selected = [workers[5]!, workers[1]!, workers[17]!, workers[1]!, "absent"];
    const check = () => {
      deepStrictEqual(service.projectEvents(), original(byId, 0, MAX_PAGE));
      for (const intervention of [undefined, "any", "unresolved", "resolved"] as const) {
        const mode = intervention === undefined ? {} : { intervention };
        comparePages(mode, 200);
        comparePages({ ...mode, workerIds: [workers[0]!] }, 11);
        comparePages({ ...mode, workerIds: selected }, 3, 73);
        comparePages({ ...mode, workerIds: [...workers].reverse(), severities: ["warning", "critical"] }, 19);
        comparePages({ ...mode, workerIds: selected, kinds: ["DECISION_REQUEST", "RISK"],
          taskId: "task-2", waveId: "wave-1", severities: ["error", "info"] }, 0, 301);
        comparePages({ ...mode, workerIds: [] }, 1);
        comparePages({ ...mode, workerIds: ["absent"] }, 1, 1_000_000);
        comparePages({ ...mode, kinds: [] }, 10);
        comparePages({ ...mode, workerIds: selected, severities: [] }, 5);
      }
    };
    check();
    const actor = controller("owner");
    const worker = await registerWorker(service, { controller: actor, workerId: workers[0]! });
    const moved = [...byId.values()].filter((event) => event.workerId === worker.workerId).slice(0, 32);
    for (const event of moved) {
      await service.resolveEvent({ mutationId: `close-${event.eventId}`, controller: actor, leaseToken: worker.token!,
        eventId: event.eventId, resolution: "closed", reason: "finished" });
    }
    check();
    const rows = [...byId.values()].filter((event) => event.workerId === worker.workerId);
    expect(service.workerEventSummary(worker.workerId)).toEqual({
      lastOrdinal: Math.max(...rows.map((event) => event.ordinal)),
      unresolvedCount: rows.filter((event) => event.state === "active"
        && (event.interventionRequired || event.kind === "DECISION_REQUEST" || event.kind === "EXCEPTION")).length,
    });
  });

  it("preserves stable tie ordering, empty scopes and final global cursor even with no rows", async () => {
    const empty = await fixture([]);
    empty.comparePages({}, 1);
    empty.comparePages({ workerIds: [] }, 7, 42);
    const events = randomHistory(7).slice(0, 50).map((event, index) => ({ ...event, ordinal: 1 + Math.floor(index / 3) }));
    const { comparePages } = await fixture(events);
    comparePages({ intervention: "any", workerIds: [...workers].reverse() }, 7);
    comparePages({ intervention: "any" }, 4);
  });
});
