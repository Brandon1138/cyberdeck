import { assertEvidenceRetainable } from "./strigoi-evidence-deletion.js";
import { createHash, randomUUID } from "node:crypto";
import { join, resolve } from "node:path";
import { z } from "zod";
import { STRIGOI_KEY, StrigoiStateSchema, type StrigoiState } from "../domain/strigoi.js";
import type { StrigoiRepository } from "../orchestration/strigoi-ports.js";
import { syncPrivateFile, writeAtomicPrivateFile } from "./atomic-private-file.js";
import { projectBindings, withBindingAuthority } from "./binding-authority.js";
import { ValidatedJournal } from "./validated-journal.js";

export class StrigoiStoreError extends Error {
  constructor(readonly code: "STRIGOI_CORRUPT_STATE" | "STRIGOI_REVISION_CONFLICT" | "STRIGOI_MUTATION_CONFLICT" | "STRIGOI_SESSION_CONFLICT" | "STRIGOI_IO_ERROR", message: string, readonly sessionId?: string, options?: ErrorOptions) { super(message, options); this.name = "StrigoiStoreError"; }
}
const RecordSchema = z.object({ revision: z.number().int().positive(), mutationId: z.string().min(1), requestHash: z.string().regex(/^[a-f0-9]{64}$/), state: StrigoiStateSchema }).strict();
const initial = (): StrigoiState => ({ schemaVersion: 1, revision: 0, desired: "disabled", incarnation: 0, retainedSessionIds: [], updatedAt: "1970-01-01T00:00:00.000Z" });
function validateAdvance(previous: StrigoiState, next: StrigoiState): void {
  if (next.incarnation < previous.incarnation) throw new Error("Resident incarnation regressed");
  const oldBinding = previous.activeBinding, binding = next.activeBinding;
  if (binding && (!oldBinding || binding.sessionId !== oldBinding.sessionId || binding.resident?.incarnation !== oldBinding.resident?.incarnation)) {
    if (next.desired !== "enabled" || next.incarnation !== previous.incarnation + 1) throw new Error("Invalid resident activation");
    if (previous.incarnation > 0) {
      const transition = next.transition;
      if (!transition || transition.phase !== "committed" || transition.expectedIncarnation !== previous.incarnation
        || transition.predecessor?.incarnation !== previous.incarnation || (oldBinding && transition.predecessor.sessionId !== oldBinding.sessionId)
        || transition.successor?.sessionId !== binding.sessionId || transition.successor.incarnation !== next.incarnation
        || !transition.packet || !next.latestPacket || JSON.stringify(transition.packet) !== JSON.stringify(next.latestPacket)) throw new Error("Incomplete resident cutover");
    }
  }
}
const hash = (expected: number, next: StrigoiState): string => createHash("sha256").update(JSON.stringify({ expected, next })).digest("hex");

/** One broker owns the directory; all instances in that broker share this serialized authority. */
export class StrigoiStore implements StrigoiRepository {
  readonly path: string;
  private readonly journal: ValidatedJournal<ReturnType<typeof projectResident>>;
  private readonly legacy: ValidatedJournal<ReturnType<typeof projectLegacy>>;
  private readonly stateDirectory: string;
  constructor(stateDirectory: string) {
    stateDirectory = resolve(stateDirectory);
    this.stateDirectory = stateDirectory;
    this.path = join(stateDirectory, "orchestration", "strigoi", "records.jsonl");
    this.journal = new ValidatedJournal(this.path, { bytes: projectResident });
    this.legacy = new ValidatedJournal(join(stateDirectory, "orchestration", "bindings.jsonl"), projectLegacy);
  }
  private enqueue<T>(work: () => Promise<T>): Promise<T> { return withBindingAuthority(this.stateDirectory, work); }
  /** Caller must hold withBindingAuthority for this state directory. */
  async readWithinAuthority(): Promise<StrigoiState> { return this.select((journal) => journal.state); }
  read(): Promise<StrigoiState> { return this.enqueue(() => this.readWithinAuthority()); }
  retentionPins(): Promise<ReadonlySet<string>> {
    return this.enqueue(() => this.select((journal) => journal.pins));
  }
  confirmMutation(mutationId: string): Promise<void> {
    return this.enqueue(async () => {
      if (!await this.select((journal) => journal.mutations.has(mutationId))) throw new StrigoiStoreError("STRIGOI_MUTATION_CONFLICT", "Unknown resident mutation");
      try { await syncPrivateFile(this.path); } catch { throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal sync failed"); }
    });
  }
  compareAndSwap(expectedRevision: number, mutationId: string, next: StrigoiState): Promise<StrigoiState> {
    return this.enqueue(async () => {
      const parsed = StrigoiStateSchema.parse(next);
      if (!mutationId || !Number.isSafeInteger(expectedRevision) || expectedRevision < 0 || parsed.revision !== expectedRevision + 1) throw new Error("Invalid Strigoi mutation");
      const requestHash = hash(expectedRevision, parsed);
      const loaded = await this.select((journal, ordinary) => ({
        state: journal.state, previous: journal.mutations.get(mutationId), pins: journal.pins,
        tail: journal.tail, committed: journal.tail.length ? journal.committed : "", ordinary,
      }));
      const previous = loaded.previous;
      if (previous) {
        if (previous.requestHash !== requestHash) throw new StrigoiStoreError("STRIGOI_MUTATION_CONFLICT", "Resident mutation ID reused");
        try { await syncPrivateFile(this.path); } catch { throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal sync failed"); }
        return structuredClone(previous.state);
      }
      if (loaded.state.revision !== expectedRevision) throw new StrigoiStoreError("STRIGOI_REVISION_CONFLICT", "Resident revision changed");
      await assertEvidenceRetainable(this.stateDirectory, [...parsed.retainedSessionIds,
        parsed.activeBinding?.sessionId, parsed.transition?.predecessor?.sessionId, parsed.transition?.successor?.sessionId]
        .filter((id): id is string => id !== undefined && !loaded.pins.has(id)));
      validateAdvance(loaded.state, parsed);
      this.checkCollision(parsed, loaded.ordinary);
      try {
        if (loaded.tail.length > 0) {
          await writeAtomicPrivateFile(`${this.path}.tail-${randomUUID()}`, JSON.stringify({ encoding: "base64", bytes: Buffer.from(loaded.tail).toString("base64") }) + "\n");
          await writeAtomicPrivateFile(this.path, loaded.committed);
        }
        await this.journal.append({ revision: parsed.revision, mutationId, requestHash, state: parsed });
        await syncPrivateFile(this.path);
      } catch { throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal write or sync failed"); }
      return structuredClone(parsed);
    });
  }
  private checkCollision(state: StrigoiState, ordinary: Map<string, { sessionId: string }>): void {
    if (state.activeBinding && [...ordinary.values()].some((binding) => binding.sessionId === state.activeBinding?.sessionId)) throw new StrigoiStoreError("STRIGOI_SESSION_CONFLICT", "Resident session conflicts with ordinary binding", state.activeBinding.sessionId);
  }
  private async select<T>(select: (journal: ReturnType<typeof projectResident>, ordinary: ReturnType<typeof projectLegacy>) => T): Promise<T> {
    const ordinary = await this.legacy.read();
    // A changed ordinary binding must still collide with an unchanged resident projection.
    return this.journal.readSelected((journal) => {
      this.checkCollision(journal.state, ordinary);
      return select(journal, ordinary);
    }).catch((error) => {
      if (error instanceof StrigoiStoreError) throw error;
      throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Resident journal unavailable or invalid", undefined, { cause: error });
    });
  }
}

function projectLegacy(legacy: string) {
  const legacyLines = legacy.split("\n");
  if (!legacy.endsWith("\n")) legacyLines.pop();
  for (const line of legacyLines) {
    try { const value = JSON.parse(line) as { key?: unknown; kind?: unknown }; if (value.key === STRIGOI_KEY || value.kind === "resident") throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Resident record in legacy binding journal"); }
    catch (e) { if (e instanceof StrigoiStoreError) throw e; }
  }
  return projectBindings(legacy);
}

function projectResident(content: Buffer) {
  const boundary = content.lastIndexOf(10) + 1;
  const committed = content.subarray(0, boundary).toString("utf8"), tail = content.subarray(boundary);
  let state = initial();
  const mutations = new Map<string, z.infer<typeof RecordSchema>>();
  const pins = new Set<string>();
  try {
    for (const line of committed.split("\n")) {
      if (!line) continue;
      const record = RecordSchema.parse(JSON.parse(line));
      if (record.revision !== state.revision + 1 || record.state.revision !== record.revision || mutations.has(record.mutationId) || hash(state.revision, record.state) !== record.requestHash) throw new Error("Invalid resident journal sequence");
      validateAdvance(state, record.state);
      for (const id of [...record.state.retainedSessionIds, record.state.activeBinding?.sessionId, record.state.transition?.predecessor?.sessionId, record.state.transition?.successor?.sessionId]) if (id) pins.add(id);
      mutations.set(record.mutationId, record); state = record.state;
    }
  } catch { throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Invalid resident journal"); }
  return { state, mutations, committed, tail, pins };
}
