import { assertEvidenceRetainable } from "./strigoi-evidence-deletion.js";
import { createHash, randomUUID } from "node:crypto";
import { join, resolve } from "node:path";
import { z } from "zod";
import { StrigoiStateSchema, type StrigoiState } from "../domain/strigoi.js";
import type { StrigoiRepository } from "../orchestration/strigoi-ports.js";
import { syncPrivateFile, writeAtomicPrivateFile } from "./atomic-private-file.js";
import { bindingProjector, type BindingProjection, withBindingAuthority } from "./binding-authority.js";
import { JournalChangedError, ValidatedJournal, type JournalFold } from "./validated-journal.js";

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
  private readonly journal: ValidatedJournal<ResidentProjection>;
  private readonly legacy: ValidatedJournal<BindingProjection>;
  private readonly stateDirectory: string;
  constructor(stateDirectory: string, bindings?: ValidatedJournal<BindingProjection>) {
    stateDirectory = resolve(stateDirectory);
    this.stateDirectory = stateDirectory;
    this.path = join(stateDirectory, "orchestration", "strigoi", "records.jsonl");
    this.journal = new ValidatedJournal(this.path, projectResident);
    this.legacy = bindings ?? new ValidatedJournal(join(stateDirectory, "orchestration", "bindings.jsonl"), bindingProjector);
  }
  private enqueue<T>(work: () => Promise<T>): Promise<T> { return withBindingAuthority(this.stateDirectory, work); }
  /** Caller must hold withBindingAuthority for this state directory. */
  async readWithinAuthority(): Promise<StrigoiState> { return this.select((journal) => journal.state); }
  bindingWithinAuthority(): Promise<StrigoiState["activeBinding"]> { return this.select(journal => journal.state.activeBinding); }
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
      const referenced = [...parsed.retainedSessionIds, parsed.activeBinding?.sessionId,
        parsed.transition?.predecessor?.sessionId, parsed.transition?.successor?.sessionId];
      for (let attempt = 0; attempt < 3; attempt++) {
        const { value: loaded, snapshot } = await this.snapshot(journal => ({
          state: journal.state, previous: journal.mutations.get(mutationId), tail: journal.tail,
          newPins: referenced.filter((id): id is string => id !== undefined && !journal.pins.has(id)),
        }));
        const previous = loaded.previous;
        if (previous) {
          if (previous.requestHash !== requestHash) throw new StrigoiStoreError("STRIGOI_MUTATION_CONFLICT", "Resident mutation ID reused");
          try { await syncPrivateFile(this.path); } catch { throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal sync failed"); }
          return previous.state;
        }
        if (loaded.state.revision !== expectedRevision) throw new StrigoiStoreError("STRIGOI_REVISION_CONFLICT", "Resident revision changed");
        await assertEvidenceRetainable(this.stateDirectory, loaded.newPins);
        validateAdvance(loaded.state, parsed);
        if (parsed.activeBinding) await this.checkCollision(parsed.activeBinding.sessionId);
        try {
          if (loaded.tail) {
            const quarantine = { encoding: "base64", bytes: Buffer.from(loaded.tail).toString("base64") };
            await writeAtomicPrivateFile(`${this.path}.tail-${randomUUID()}`, JSON.stringify(quarantine) + "\n");
            await this.journal.repairTail(snapshot);
            continue; // The replacement has a new identity. Revalidate it before appending.
          }
          await this.journal.append({ revision: parsed.revision, mutationId, requestHash, state: parsed }, snapshot);
          await syncPrivateFile(this.path);
          return structuredClone(parsed);
        } catch (error) {
          if (error instanceof JournalChangedError) continue;
          throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal write or sync failed");
        }
      }
      throw new StrigoiStoreError("STRIGOI_IO_ERROR", "Resident journal kept changing during mutation");
    });
  }
  private async checkCollision(sessionId: string | undefined): Promise<void> {
    const collision = await this.legacy.readSelected(({ legacyResident, keysBySession }) => {
      if (legacyResident) throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Resident record in legacy binding journal");
      return sessionId !== undefined && keysBySession.has(sessionId);
    });
    if (collision) throw new StrigoiStoreError("STRIGOI_SESSION_CONFLICT", "Resident session conflicts with ordinary binding", sessionId);
  }
  private async select<T>(select: (journal: ResidentProjection) => T): Promise<T> {
    return (await this.snapshot(select)).value;
  }
  private async snapshot<T>(select: (journal: ResidentProjection) => T) {
    const { value: { sessionId, value }, snapshot } = await this.journal.readSnapshot(journal => ({
      sessionId: journal.state.activeBinding?.sessionId, value: select(journal),
    })).catch((error) => {
      if (error instanceof StrigoiStoreError) throw error;
      throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Resident journal unavailable or invalid", undefined, { cause: error });
    });
    // Ordinary changes can collide with an unchanged resident projection.
    await this.checkCollision(sessionId);
    return { value, snapshot };
  }
}

interface ResidentProjection {
  state: StrigoiState;
  mutations: Map<string, z.infer<typeof RecordSchema>>;
  pins: Set<string>;
  tail?: Buffer;
}

const projectResident: JournalFold<ResidentProjection> = {
  initial: () => ({ state: initial(), mutations: new Map(), pins: new Set() }),
  tail(journal, bytes) { journal.tail = bytes; },
  fold(journal, line) {
    if (!line) return;
    const { state, mutations, pins } = journal;
    try {
      const record = RecordSchema.parse(JSON.parse(line));
      if (record.revision !== state.revision + 1 || record.state.revision !== record.revision || mutations.has(record.mutationId)
        || hash(state.revision, record.state) !== record.requestHash) throw new Error("Invalid resident journal sequence");
      validateAdvance(state, record.state);
      for (const id of [...record.state.retainedSessionIds, record.state.activeBinding?.sessionId,
        record.state.transition?.predecessor?.sessionId, record.state.transition?.successor?.sessionId]) if (id) pins.add(id);
      mutations.set(record.mutationId, record);
      journal.state = record.state;
    } catch { throw new StrigoiStoreError("STRIGOI_CORRUPT_STATE", "Invalid resident journal"); }
  },
};
