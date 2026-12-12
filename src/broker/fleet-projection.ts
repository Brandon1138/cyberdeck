import { randomUUID } from "node:crypto";
import { stat } from "node:fs/promises";
import { isDeepStrictEqual } from "node:util";
import type {
  FleetOrchestratorOwnershipView, FleetProjectionReply, FleetProjectionSnapshot, FleetWorkerCoordinationView,
} from "../domain/fleet-projection.js";
import type { SessionRecord } from "../domain/session.js";
import type { OrchestratorBinding } from "../domain/orchestrator.js";
import { recordedRuntimePresence } from "../domain/session-runtime-presence.js";
import type { StrigoiFleetView } from "../domain/strigoi.js";
import { strigoiFleetView } from "../domain/strigoi-view.js";
import type { StrigoiInspection } from "../orchestration/strigoi-ports.js";
import type { ObservedWorkerCoordinationService } from "./observed-worker-coordination.js";
import type { BrokerServerOptions } from "./server/options.js";
import { fleetOrchestratorOwnership, fleetWorkerCoordinationView } from "./worker-coordination-view.js";

export interface RetainedFleetProjection { version: string; snapshot: FleetProjectionSnapshot }
type Thread = FleetProjectionSnapshot["threads"][number];
type CoordinationSignals = Partial<Pick<ObservedWorkerCoordinationService,
  "onSubjectChanged" | "onEventSubmitted" | "onHandoffCommitted">>;
type Delta = Extract<FleetProjectionReply, { kind: "delta" }>;
interface Entry { thread: Thread; serialized: string; revision: number; index: number }
interface Metadata {
  owners: Map<string, FleetOrchestratorOwnershipView>;
  coordination: Map<string, FleetWorkerCoordinationView>;
  residents: Map<string, StrigoiFleetView>;
}
interface Stamps {
  bindings: string | undefined;
  resident: string | undefined;
  projects: string | undefined;
}

const VALIDATE_MS = 2_000;

// The production sources expose journal paths, but list-only ports need not. Stamps
// are dirty hints only. Capture BEFORE reading so an intervening append cannot mark
// an older projection as fresh. Only the store may parse or validate the actual data.
async function stamp(source: unknown): Promise<string | undefined> {
  if (!source || typeof source !== "object" || !("path" in source) || typeof source.path !== "string") return;
  try {
    const info = await stat(source.path, { bigint: true });
    return `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return "missing";
    throw error;
  }
}

function ownerViews(bindings: OrchestratorBinding[], includes: (id: string) => boolean) {
  const views = fleetOrchestratorOwnership(bindings.filter(binding => includes(binding.sessionId)));
  return new Map(views.map(view => [view.sessionId, view]));
}

function residentViews(resident: StrigoiInspection | undefined) {
  const views = new Map<string, StrigoiFleetView>();
  if (!resident) return views;
  const ids = new Set(resident.state.retainedSessionIds);
  if (resident.state.activeBinding) ids.add(resident.state.activeBinding.sessionId);
  for (const id of ids) {
    const view = strigoiFleetView(resident, id);
    if (view) views.set(id, structuredClone(view));
  }
  return views;
}

/**
 * One projection per broker, one retained generation per connection. The cache is display-only:
 * no action, grant, handoff or persistence decision consults it. A lagging peer outside the
 * last delta's base gets a full resync rather than a chain of intermediate generations.
 */
export class FleetProjection {
  readonly epoch = randomUUID();
  private revision = 0;
  private entries = new Map<string, Entry>();
  private current: RetainedFleetProjection | undefined;
  private delta: Delta | undefined;
  private metadata: Metadata = { owners: new Map(), coordination: new Map(), residents: new Map() };
  private readonly dirty = new Set<string>();
  private readonly subjects = new Set<string>();
  private validateAt = 0;
  private pending: Promise<void> | undefined;
  private readonly observable: boolean;
  private stamps: Stamps | undefined;
  private observing = false;

  constructor(private readonly options: BrokerServerOptions, private readonly now = () => performance.now()) {
    const { registry } = options;
    // Without authoritative per-id reads (including current runtime ownership) use
    // conservative reconciliation. A list-only source can change truth without a record edit.
    this.observable = typeof registry.get === "function" && typeof registry.runtimePresence === "function"
      && typeof registry.onSessionUpdate === "function";
  }

  private observe(): void {
    // Broker-lifetime observers only, independent of the number of subscribed sockets.
    // Once a validation is due, it supersedes pending ids even if Fleet stays closed for days.
    const mark = (ids: Set<string>, id: string) => {
      if (this.now() < this.validateAt) ids.add(id);
    };
    const session = (id: string) => mark(this.dirty, id);
    const subject = (id: string) => mark(this.subjects, id);
    const { registry } = this.options;
    registry.onSessionUpdate(session);
    registry.onControllerReleased?.(session);
    registry.onInstructionState?.(update => session(update.sessionId));
    const coordination = this.options.workerCoordination as CoordinationSignals | undefined;
    coordination?.onSubjectChanged?.(subject);
    coordination?.onEventSubmitted?.(event => subject(event.workerId));
    coordination?.onHandoffCommitted?.(input => input.members.forEach(member => subject(member.subjectId)));
    this.observing = true;
  }

  async read(baseVersion?: string, previous?: RetainedFleetProjection): Promise<{
    reply: FleetProjectionReply; retained: RetainedFleetProjection;
  }> {
    // Include a validation on an explicit action resync, even when the previous generation
    // was recent. Rename, reorder, retention and project edits need not emit a session event.
    while (this.pending) await this.pending;
    if (this.observable && !this.observing) this.observe();
    this.pending = this.refresh(baseVersion === undefined || previous?.version !== baseVersion);
    try { await this.pending; }
    catch (error) {
      // Staged metadata may have been read before a later source failed. Rebuild on retry.
      this.validateAt = 0;
      throw error;
    } finally {
      this.pending = undefined;
    }

    const retained = this.current!;
    const { version, snapshot } = retained;
    if (previous !== undefined && previous.version === baseVersion) {
      if (version === baseVersion) return { reply: { kind: "unchanged", version }, retained };
      if (this.delta?.baseVersion === baseVersion) return { reply: this.delta, retained };
    }
    return { reply: { kind: "full", version, snapshot }, retained };
  }

  private async refresh(resync: boolean): Promise<void> {
    if (!this.observable) return this.validate();
    const { orchestratorBindings: bindings, fleetPreferences, fleetProjects, strigoi } = this.options;
    const [bindingStamp, residentStamp, projectStamp] = await Promise.all([stamp(bindings),
      stamp(bindings && "strigoi" in bindings ? bindings.strigoi : undefined), stamp(fleetPreferences)]);
    if (resync || !this.current || !this.stamps || this.now() >= this.validateAt) {
      await this.validate();
    } else {
      // Binding enumeration includes the active resident. Rebinding may remove one
      // owner's sigil and add another even when neither session record changed.
      const residentChanged = residentStamp !== this.stamps.resident;
      if (bindings && (residentChanged || bindingStamp !== this.stamps.bindings)) {
        const owners = ownerViews(await bindings.list(), id => this.entries.has(id));
        this.markChanges(this.metadata.owners, owners);
        this.metadata.owners = owners;
      }
      if (strigoi && (residentChanged || [...this.dirty].some(id => this.metadata.residents.get(id)?.canonical))) {
        const residents = residentViews(await strigoi.inspect().catch(() => undefined));
        this.markChanges(this.metadata.residents, residents);
        this.metadata.residents = residents;
      }
      const projects = fleetProjects && projectStamp !== this.stamps.projects
        ? await fleetProjects.list() : this.current.snapshot.projects;
      if (!this.updateDirty(projects)) await this.validate();
    }
    this.stamps = { bindings: bindingStamp, resident: residentStamp, projects: projectStamp };
  }

  private markChanges<T>(before: Map<string, T>, after: Map<string, T>): void {
    for (const id of new Set([...before.keys(), ...after.keys()])) {
      if (this.entries.has(id) && !isDeepStrictEqual(before.get(id), after.get(id))) this.dirty.add(id);
    }
  }

  /** No async boundary between lifecycle, generation, runtime presence and provider truth. */
  private managed(record: SessionRecord, metadata: Metadata): Thread {
    const { id } = record;
    const { launchRecord: _launch, providerInstructions: _instructions, imageAttachments: _images, ...compact } = record;
    const strigoi = metadata.residents.get(id);
    if (strigoi?.canonical) compact.name = `Strigoi #${strigoi.incarnation}`;
    const owner = metadata.owners.get(id);
    const coordination = metadata.coordination.get(id);
    return {
      record: compact,
      ...(strigoi ? { strigoi } : {}),
      workerTruth: this.options.registry.workerTruth(id),
      runtimePresence: this.options.registry.runtimePresence?.(id) ?? recordedRuntimePresence(record),
      ...(coordination ? { coordination } : {}),
      ...(owner ? { controllerId: owner.controllerId } : {}),
      ...(owner?.createdBy ? { createdBy: owner.createdBy } : {}),
    };
  }

  private entry(thread: Thread, index: number): Entry {
    const old = this.entries.get(thread.record.id);
    // Fallback validation and lease renewals often touch rows whose display didn't change.
    // Avoid even serializing those. Omitted undefined fields also cannot change the wire.
    if (old && isDeepStrictEqual(old.thread, thread)) return old.index === index ? old : { ...old, index };
    const serialized = JSON.stringify(thread);
    if (old?.serialized === serialized) return old.index === index ? old : { ...old, index };
    return { thread: structuredClone(thread), serialized, index, revision: this.revision + 1 };
  }

  /** Return false when a structural change needs fresh membership, native edges or ownership. */
  private updateDirty(projects: readonly string[] | undefined): boolean {
    const snapshot = this.current!.snapshot;
    const projectsChanged = !isDeepStrictEqual(projects, snapshot.projects);
    if (!this.dirty.size && !this.subjects.size && !projectsChanged) return true;
    const { registry, workerCoordination } = this.options;
    for (const id of this.subjects) {
      const subject = workerCoordination?.getSubject?.(id);
      // The join key is the recorded resource, not necessarily the coordination subject id.
      if (!subject || subject.resources.sessionId !== id) return false;
      const view = fleetWorkerCoordinationView([subject])[0];
      const old = this.metadata.coordination.get(id);
      if (!view || old && old.subjectId !== id) return false;
      if (isDeepStrictEqual(old, view)) continue;
      this.metadata.coordination.set(id, view);
      this.dirty.add(id);
    }
    const updates: Entry[] = [];
    for (const id of this.dirty) {
      const old = this.entries.get(id);
      if (!old || old.thread.nativeAgent) return false;
      let record: SessionRecord;
      try { record = registry.get(id); }
      catch (error) {
        if ((error as { code?: string }).code === "SESSION_NOT_FOUND") return false;
        throw error;
      }
      if (!record || record.generation !== old.thread.record.generation) return false;
      const entry = this.entry(this.managed(record, this.metadata), old.index);
      if (entry !== old) updates.push(entry);
    }
    this.dirty.clear();
    this.subjects.clear();
    if (!updates.length && !projectsChanged) return true;
    // Copy only the vector of references. Older connections keep their own unchanged vector.
    const threads = updates.length ? snapshot.threads.slice() : snapshot.threads;
    for (const entry of updates) {
      this.entries.set(entry.thread.record.id, entry);
      threads[entry.index] = entry.thread;
    }
    this.publish({ ...snapshot, threads, ...(projectsChanged && projects ? { projects: [...projects] } : {}) },
      updates.map(entry => entry.thread), []);
    return true;
  }

  /**
   * Source ports without a change feed (including external journal edits and native discovery)
   * are checked independently of session activity. Collect asynchronous data first, then take
   * a coherent registry observation and reject native edges whose root generation moved.
   */
  private async validate(): Promise<void> {
    const { registry, orchestratorBindings, fleetProjects, nativeAgents, strigoi, workerCoordination } = this.options;
    const [bindings, projects] = await Promise.all([orchestratorBindings?.list() ?? [], fleetProjects?.list()]);
    const native = await nativeAgents?.list(registry.list()) ?? [];
    const resident = await strigoi?.inspect().catch(() => undefined);
    const sessions = registry.list();
    const records = new Map(sessions.map(record => [record.id, record]));
    const subjects = (workerCoordination?.listSubjects() ?? []).filter(subject => records.has(subject.resources.sessionId ?? ""));
    const metadata: Metadata = {
      owners: ownerViews(bindings, id => records.has(id)),
      coordination: new Map(fleetWorkerCoordinationView(subjects).map(view => [view.sessionId, view])),
      residents: residentViews(resident),
    };
    const entries = new Map<string, Entry>();
    const threads: Thread[] = [], upsert: Thread[] = [];
    let reordered = false;
    const add = (thread: Thread) => {
      const id = thread.record.id;
      const index = threads.length;
      const entry = this.entry(thread, index);
      if (this.entries.get(id)?.index !== index) reordered = true;
      if (entry.revision > this.revision) upsert.push(entry.thread);
      entries.set(id, entry);
      threads.push(entry.thread);
    };
    for (const record of sessions) add(this.managed(record, metadata));
    for (const thread of native) {
      const root = thread.nativeAgent && records.get(thread.nativeAgent.rootSessionId);
      if (!root || root.generation !== thread.nativeAgent?.rootGeneration || entries.has(thread.record.id)) continue;
      add(thread);
    }
    const remove = [...this.entries.keys()].filter(id => !entries.has(id));
    const notice = nativeAgents?.notice;
    const previous = this.current?.snapshot;
    if (!previous || upsert.length || remove.length || reordered || notice !== previous.nativeAgentNotice
      || !isDeepStrictEqual(projects, previous.projects)) {
      this.publish({ currentLayout: "sessions", threads,
        ...(notice === undefined ? {} : { nativeAgentNotice: notice }),
        ...(projects === undefined ? {} : { projects: [...projects] }),
      }, upsert, remove, reordered || !!remove.length);
    }
    this.entries = entries;
    this.metadata = metadata;
    this.dirty.clear();
    this.subjects.clear();
    this.validateAt = this.now() + VALIDATE_MS;
  }

  private publish(snapshot: FleetProjectionSnapshot, upsert: Thread[], remove: string[], reordered = false): void {
    const version = `${this.epoch}:${++this.revision}`;
    const previous = this.current;
    this.current = { version, snapshot };
    this.delta = undefined;
    // Send full for a majority change. Unchanged optional metadata is inherited from
    // the exact base, including the distinction between no registry and no projects.
    if (!previous || !snapshot.threads.length || upsert.length + remove.length > snapshot.threads.length / 2
      || previous.snapshot.projects !== undefined && snapshot.projects === undefined) return;
    this.delta = {
      kind: "delta", baseVersion: previous.version, version, upsert, remove, currentLayout: "sessions",
      ...(reordered ? { order: snapshot.threads.map(thread => thread.record.id) } : {}),
      ...(snapshot.nativeAgentNotice === previous.snapshot.nativeAgentNotice
        ? {} : { nativeAgentNotice: snapshot.nativeAgentNotice ?? null }),
      ...(snapshot.projects === undefined || isDeepStrictEqual(snapshot.projects, previous.snapshot.projects)
        ? {} : { projects: snapshot.projects }),
    };
  }
}
