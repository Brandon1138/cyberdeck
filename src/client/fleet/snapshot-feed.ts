import type { FleetProjectionReply } from "../../domain/fleet-projection.js";
import type { FleetSnapshot, FleetTransport, InteractiveFleetTransport } from "./state.js";
import { collectFleetSnapshot } from "./transport.js";
import { callerDeadline } from "../../orchestration/caller-deadline.js";

function requestProjection(client: FleetTransport, version?: string) {
  return client.requestWithDeadline === undefined
    ? client.request<FleetProjectionReply>("fleet.snapshot", { version })
    : client.requestWithDeadline<FleetProjectionReply>("fleet.snapshot", { version }, 5_000);
}

/** A flat session.list would drop the tree between the action and the next feed update. */
export async function collectAfterSessionChange(client: FleetTransport, current: FleetSnapshot): Promise<FleetSnapshot> {
  if (current.currentLayout !== "sessions") return collectFleetSnapshot(client);
  const reply = await callerDeadline(requestProjection(client), 5_000, "Fleet refresh");
  if (reply?.kind !== "full") throw new Error("Expected a full Fleet snapshot after the session change");
  return reply.snapshot;
}

/** One outstanding refresh and one pending invalidation, independently of visual frame wakeups. */
export class FleetSnapshotFeed {
  snapshot: FleetSnapshot = { threads: [] };
  error: string | undefined;
  private version: string | undefined;
  private positions: Map<string, number> | undefined;
  private generation = 0;
  private compact = true;
  private inFlight: Promise<void> | undefined;
  private pending = false;
  private disposed = false;
  private disconnected = false;
  private started = false;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private validateAt: number | undefined;
  private coalesce: ReturnType<typeof setTimeout> | undefined;
  private unsubscribe: (() => void)[] = [];
  private lastSuccess: number | undefined;
  private staleTimer: ReturnType<typeof setTimeout> | undefined;
  private observation: AbortController | undefined;
  private legacyInFlight: Promise<FleetSnapshot> | undefined;
  private legacyGeneration = 0;
  private notify = () => {};
  private reconnect: (() => Promise<InteractiveFleetTransport>) | undefined;
  private connected = (_client: InteractiveFleetTransport) => {};
  private closed = () => {};
  constructor(private client: InteractiveFleetTransport) {
    this.compact = client.fleetProjection === true;
    this.observeClosure();
  }

  start(notify: () => void, options: {
    reconnect?: () => Promise<InteractiveFleetTransport>;
    connected?: (client: InteractiveFleetTransport) => void;
    closed?: () => void;
  } = {}): void {
    this.notify = notify; this.reconnect = options.reconnect;
    this.connected = options.connected ?? this.connected; this.closed = options.closed ?? this.closed;
    this.started = true;
    this.listen();
    if (this.disconnected) this.disconnect();
    this.scheduleValidation();
  }

  // Warm replies count down to the same authoritative check. Older brokers validate
  // every snapshot themselves. A pending 100 ms coalesce must not delay a due poll.
  private scheduleValidation(): void {
    if (!this.started || this.disposed) return;
    if (this.timer !== undefined) clearTimeout(this.timer);
    // A discarded version also discards its deadline. Resync via the 100 ms coalesce.
    const remaining = this.version === undefined || this.validateAt === undefined
      ? 2_000 : Math.ceil(this.validateAt - performance.now());
    this.timer = setTimeout(() => void this.refresh().catch(() => {}),
      this.compact ? Math.max(1, Math.min(2_000, remaining)) : 100);
  }

  invalidate(): void {
    if (this.disposed) return;
    this.pending = true;
    if (this.inFlight !== undefined || this.coalesce !== undefined) return;
    this.coalesce = setTimeout(() => {
      this.coalesce = undefined;
      void this.refresh().catch(() => { /* Keep cached display; retry on the fallback interval. */ });
    }, 100);
  }

  /** Actions may return a newer full snapshot. Fence pending replies and resync its wire version. */
  resync(snapshot: FleetSnapshot): void {
    this.snapshot = snapshot; this.positions = undefined; this.version = undefined; this.generation++;
    this.invalidate();
  }

  refresh(): Promise<void> {
    if (this.inFlight !== undefined) { this.pending = true; return this.inFlight; }
    if (this.timer !== undefined) clearTimeout(this.timer);
    if (this.coalesce !== undefined) { clearTimeout(this.coalesce); this.coalesce = undefined; }
    this.pending = false;
    this.observation = new AbortController();
    const generation = this.generation;
    const before = this.snapshot;
    this.staleTimer = setTimeout(() => {
      const age = this.lastSuccess === undefined ? "no snapshot yet" : `${Math.floor((Date.now() - this.lastSuccess) / 1_000)}s old`;
      this.error = `Fleet refresh pending; cached data is stale (${age}).`;
      if (!this.disposed) this.notify();
    }, 2_000);
    const operation = callerDeadline(this.collect(generation, performance.now() + 5_000), 5_000, "Fleet refresh", this.observation.signal).then(() => {
      const changed = before !== this.snapshot || this.error !== undefined;
      this.error = undefined;
      this.lastSuccess = Date.now();
      if (!this.disposed && changed) this.notify();
    }).catch((error: unknown) => {
      // A late reply must not overwrite a later refresh or an action snapshot.
      this.generation++;
      this.validateAt = undefined;
      if (isDisconnected(error)) this.disconnect();
      this.error = `Fleet refresh failed; showing cached data: ${error instanceof Error ? error.message : String(error)}`;
      if (!this.disposed) this.notify();
      throw error;
    });
    this.inFlight = operation.finally(() => {
      if (this.staleTimer !== undefined) clearTimeout(this.staleTimer);
      this.inFlight = undefined;
      if (this.pending) this.invalidate();
      this.scheduleValidation();
    });
    return this.inFlight;
  }

  private async collect(generation: number, deadline: number): Promise<void> {
    if (this.disconnected) {
      if (this.reconnect === undefined) return;
      const client = await this.reconnect();
      if (this.disposed || generation !== this.generation) { client.close(); return; }
      this.client = client; this.disconnected = false; this.version = undefined; this.compact = client.fleetProjection === true;
      this.connected(client); this.listen();
    }
    if (!this.compact) {
      await this.collectLegacy(generation, deadline);
      return;
    }
    const pendingCheck = this.version !== undefined && this.validateAt !== undefined && performance.now() < this.validateAt
      ? this.validateAt : Infinity;
    let reply: FleetProjectionReply;
    try { reply = await requestProjection(this.client, this.version); }
    catch (error) {
      if (this.disposed || generation !== this.generation) return;
      if (!(typeof error === "object" && error !== null && "code" in error && error.code === "METHOD_NOT_FOUND")) throw error;
      this.compact = false; await this.collectLegacy(generation, deadline); return;
    }
    if (this.disposed || generation !== this.generation) return;
    // Structural fallback also supports simple older transports; only the wire broker sends versions.
    if (typeof reply !== "object" || reply === null || !("kind" in reply)) {
      this.compact = false; await this.collectLegacy(generation, deadline); return;
    }
    if (reply.kind === "full") {
      this.snapshot = reply.snapshot;
      this.positions = undefined;
    } else if (reply.kind === "delta") {
      if (reply.baseVersion !== this.version) { this.version = undefined; this.pending = true; return; }
      const threads = this.applyRows(reply);
      if (!threads) { this.version = undefined; this.pending = true; return; }
      this.snapshot = { ...this.snapshot, threads,
        ...(reply.currentLayout === undefined ? {} : { currentLayout: reply.currentLayout }),
        ...(reply.nativeAgentNotice === undefined ? {} : { nativeAgentNotice: reply.nativeAgentNotice ?? undefined }),
        ...(reply.projects === undefined ? {} : { projects: reply.projects }) };
    } else if (reply.version !== this.version) { this.version = undefined; this.pending = true; return; }
    this.version = reply.version;
    // Transit time on an intervening reply cannot push an already scheduled check later.
    this.validateAt = reply.validateInMs === undefined ? undefined
      : Math.min(pendingCheck, performance.now() + reply.validateInMs);
  }

  private applyRows(reply: Extract<FleetProjectionReply, { kind: "delta" }>): FleetSnapshot["threads"] | undefined {
    const current = this.snapshot.threads;
    if (!reply.order && !reply.remove.length) {
      if (!reply.upsert.length) return current;
      const positions = this.positions ??= new Map(current.map((thread, index) => [thread.record.id, index]));
      if (reply.upsert.every(thread => positions.has(thread.record.id))) {
        const next = current.slice();
        for (const thread of reply.upsert) next[positions.get(thread.record.id)!] = thread;
        return next;
      }
    }
    // Structural updates may insert rows without an explicit order on older brokers.
    const rows = new Map(current.map(thread => [thread.record.id, thread]));
    for (const id of reply.remove) rows.delete(id);
    for (const thread of reply.upsert) rows.set(thread.record.id, thread);
    this.positions = undefined;
    if (!reply.order) return [...rows.values()];
    if (reply.order.length !== rows.size || new Set(reply.order).size !== rows.size
      || reply.order.some(id => !rows.has(id))) return;
    return reply.order.map(id => rows.get(id)!);
  }

  private async collectLegacy(generation: number, deadline: number): Promise<void> {
    const client = this.client;
    if (this.legacyInFlight === undefined) this.legacyGeneration = generation;
    const sourceGeneration = this.legacyGeneration;
    const operation = this.legacyInFlight ?? collectFleetSnapshot({ request: <T = unknown>(method: string, params: unknown) => {
      const remaining = Math.max(0, deadline - performance.now());
      if (remaining === 0 || generation !== this.generation || this.disposed) return Promise.reject(new Error("Fleet refresh expired"));
      return client.requestWithDeadline === undefined ? client.request<T>(method, params)
        : client.requestWithDeadline<T>(method, params, remaining);
    } });
    this.legacyInFlight = operation;
    void operation.then(() => { if (this.legacyInFlight === operation) this.legacyInFlight = undefined; },
      () => { if (this.legacyInFlight === operation) this.legacyInFlight = undefined; });
    const snapshot = await operation;
    if (sourceGeneration !== generation) {
      this.pending = true;
      throw new Error("Expired Fleet response discarded; refreshing current data");
    }
    if (generation === this.generation && !this.disposed) this.snapshot = snapshot;
    else this.pending = true;
  }

  private listen(): void {
    for (const unsubscribe of this.unsubscribe.splice(0)) unsubscribe();
    this.observeClosure();
    if (this.disconnected) return;
    this.unsubscribe.push(this.client.onFrame((frame) => {
      if (frame.type === "fleet-invalidated") this.invalidate();
    }));
    const client = this.client;
    void client.request("fleet.subscribe", {}).then(() => { if (client === this.client) this.invalidate(); }).catch((error: unknown) => {
      if (client === this.client && isDisconnected(error)) this.disconnect();
    });
  }

  private observeClosure(): void {
    this.unsubscribe.push(this.client.onClose(() => this.disconnect()));
  }

  private disconnect(): void {
    if (this.disposed) return;
    if (!this.disconnected) {
      this.disconnected = true; this.version = undefined; this.generation++;
    }
    // Initial loading can outlive its transport. Retain closure until start supplies callbacks.
    if (!this.started) return;
    if (this.reconnect === undefined) this.closed();
    else { this.error = "Broker disconnected; showing cached Fleet while reconnecting."; this.notify(); this.invalidate(); }
  }

  dispose(): void {
    this.disposed = true;
    this.observation?.abort();
    this.generation++;
    if (this.staleTimer !== undefined) clearTimeout(this.staleTimer);
    if (this.timer !== undefined) clearTimeout(this.timer);
    if (this.coalesce !== undefined) clearTimeout(this.coalesce);
    for (const unsubscribe of this.unsubscribe.splice(0)) unsubscribe();
    if (!this.disconnected) void this.client.request("fleet.unsubscribe", {}).catch(() => {});
  }
}
function isDisconnected(error: unknown): boolean {
  return typeof error === "object" && error !== null && "code" in error && error.code === "BROKER_DISCONNECTED";
}
