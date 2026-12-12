import { afterEach, describe, expect, it, vi } from "vitest";
import {
  IntegrationBroker, cleanupBrokers, controller, registerWorker, submit, workerEvent,
} from "../integration/worker-coordination-harness.js";

afterEach(cleanupBrokers);

describe("committed worker event indexes", () => {
  it("counts original receipt times across resolution, out-of-order replay, rollback and strict expiry", async () => {
    const broker = await IntegrationBroker.open({ eventRateLimit: 2, eventRateWindowMs: 10 });
    const actor = controller("owner");
    const worker = await registerWorker(broker.service, { controller: actor });
    const risk = (sequence: number) => workerEvent(worker, worker.version!, sequence, { kind: "RISK" });
    const send = (event: ReturnType<typeof risk>) => submit(broker.service, actor, worker.token!, event);
    const first = risk(1);
    expect((await send(first)).code).toBe("accepted");
    broker.advance(5);
    expect((await send(risk(2))).code).toBe("accepted");
    broker.advance(3);
    await broker.service.resolveEvent({
      mutationId: "move-first", controller: actor, leaseToken: worker.token!,
      eventId: first.eventId, resolution: "closed", reason: "finished",
    });
    expect((await send(risk(3))).errorCode).toBe("RATE_LIMITED");
    broker.advance(2);
    expect((await send(risk(3))).code).toBe("accepted");
    // Ordinal order now gives receipt times 5, 0, 10. Only 5 and 10 count at t=10.
    await broker.restart();
    expect((await send(risk(4))).errorCode).toBe("RATE_LIMITED");
    broker.advance(-8);
    expect((await send(risk(4))).errorCode).toBe("RATE_LIMITED");
    broker.advance(13);
    expect((await send(risk(4))).code).toBe("accepted");
    expect((await send(risk(5))).errorCode).toBe("RATE_LIMITED");
  });

  it("keeps the previous version and cursor through a failed append, then replays a sequence gap", async () => {
    const broker = await IntegrationBroker.open({ eventRateLimit: 2 });
    const actor = controller("owner");
    const worker = await registerWorker(broker.service, { controller: actor });
    const first = workerEvent(worker, worker.version!, 5);
    const next = workerEvent(worker, worker.version!, 12);
    const { service } = broker;
    const send = (event: typeof first) => submit(service, actor, worker.token!, event);
    await expect(send(first)).resolves.toMatchObject({ sequenceGap: { expected: 1, received: 5 } });
    const before = service.projectEvents();
    vi.spyOn(broker.store, "append").mockRejectedValueOnce(new Error("append failed"));
    await expect(send(next)).rejects.toThrow("append failed");
    expect(service.findEvent(next.eventId)).toBeUndefined();
    expect(service.findEvent(first.eventId)).toMatchObject({ state: "active" });
    expect(service.nextSequence(worker.workerId)).toBe(6);
    expect(service.projectEvents()).toEqual(before);
    const accepted = await send(next);
    expect(accepted).toMatchObject({
      code: "accepted", sequenceGap: { expected: 6, received: 12 }, supersededEventIds: [first.eventId],
    });
    expect(await send(next)).toEqual(accepted);
    expect(service.nextSequence(worker.workerId)).toBe(13);
    await service.resolveEvent({
      mutationId: "resolve-old", controller: actor, leaseToken: worker.token!,
      eventId: first.eventId, resolution: "closed", reason: "finished",
    });
    await broker.restart({ eventRateLimit: 10 });
    expect(broker.service.findEvent(first.eventId)).toMatchObject({ state: "closed", sequence: 5 });
    expect(broker.service.nextSequence(worker.workerId)).toBe(13);
    const stale = workerEvent(worker, worker.version!, 11, { kind: "RISK" });
    await expect(submit(broker.service, actor, worker.token!, stale)).resolves.toMatchObject({
      code: "rejected", errorCode: "SEQUENCE_OUT_OF_ORDER", expectedSequence: 13,
    });
  });
});
