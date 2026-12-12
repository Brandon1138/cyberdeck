import { join } from "node:path";
import {
  STRIGOI_KEY,
  OrchestratorBindingResetSchema,
  OrchestratorBindingSchema,
  type OrchestratorBinding,
} from "../domain/orchestrator.js";
import { bindingProjector, type BindingProjection, withBindingAuthority } from "./binding-authority.js";
import { StrigoiStore, StrigoiStoreError } from "./strigoi-store.js";
import { ValidatedJournal } from "./validated-journal.js";

/** Append-only latest-binding registry. Rebinding never erases the prior audit trail. */
export class OrchestratorStore {
  readonly path: string;
  readonly strigoi: StrigoiStore;
  private readonly stateDirectory: string;
  private readonly journal: ValidatedJournal<BindingProjection>;

  constructor(stateDirectory: string) {
    this.stateDirectory = stateDirectory;
    this.path = join(stateDirectory, "orchestration", "bindings.jsonl");
    this.journal = new ValidatedJournal(this.path, bindingProjector);
    this.strigoi = new StrigoiStore(stateDirectory, this.journal);
  }

  /** Internal boundary: hold the canonical queue through final checks and effect.
   * Nested store reads/writes reuse it; acquire Strigoi admission before entering.
   */
  withAuthority<T>(apply: () => Promise<T>): Promise<T> {
    return withBindingAuthority(this.stateDirectory, apply);
  }

  async get(key: string): Promise<OrchestratorBinding | undefined> {
    return withBindingAuthority(this.stateDirectory, async () => {
      if (key === STRIGOI_KEY) return this.strigoi.bindingWithinAuthority();
      const binding = await this.journal.readSelected(({ latest }) => latest.get(key));
      if (binding) await this.residentIfValid(binding.sessionId);
      return binding;
    });
  }

  async list(): Promise<OrchestratorBinding[]> {
    return withBindingAuthority(this.stateDirectory, async () => {
      const bindings = await this.journal.readSelected(({ latest }) => [...latest.values()]);
      try {
        const resident = await this.residentIfValid();
        if (resident) bindings.push(resident);
      } catch (error) {
        if (!(error instanceof StrigoiStoreError) || error.code !== "STRIGOI_SESSION_CONFLICT" || !error.sessionId) throw error;
        return bindings.filter((binding) => binding.sessionId !== error.sessionId);
      }
      return bindings;
    });
  }

  async findBySessionId(sessionId: string): Promise<OrchestratorBinding | undefined> {
    return withBindingAuthority(this.stateDirectory, async () => {
      const ordinary = await this.journal.readSelected(({ latest, keysBySession }) => {
        const keys = keysBySession.get(sessionId);
        if (!keys) return undefined;
        if (keys.size === 1) return latest.get(keys.values().next().value!);
        // Preserve first-binding order for legacy duplicate session IDs, even after rebinds.
        for (const binding of latest.values()) if (binding.sessionId === sessionId) return binding;
      });
      if (ordinary) { await this.residentIfValid(ordinary.sessionId); return ordinary; }
      const resident = await this.strigoi.bindingWithinAuthority();
      return resident?.sessionId === sessionId ? resident : undefined;
    });
  }

  async put(binding: OrchestratorBinding): Promise<void> {
    const parsed = OrchestratorBindingSchema.parse(binding);
    if (parsed.kind === "resident" || parsed.key === STRIGOI_KEY) throw new Error("Resident binding requires Strigoi CAS");
    await withBindingAuthority(this.stateDirectory, async () => {
      const established = await this.journal.readSelected(({ latest, keysBySession }) =>
        latest.get(parsed.key)?.sessionId === parsed.sessionId && keysBySession.get(parsed.sessionId)?.size === 1);
      const resident = established
        ? await this.residentIfValid(parsed.sessionId)
        : await this.strigoi.bindingWithinAuthority();
      if (resident?.sessionId === parsed.sessionId) throw new StrigoiStoreError("STRIGOI_SESSION_CONFLICT", "Resident session conflicts with ordinary binding", parsed.sessionId);
      await this.journal.append(parsed);
    });
  }

  async reset(key: string, resetAt = new Date().toISOString()): Promise<void> {
    if (key === STRIGOI_KEY) throw new Error("Resident binding requires Strigoi CAS");
    const parsed = OrchestratorBindingResetSchema.parse({ recordType: "reset", key, resetAt });
    await withBindingAuthority(this.stateDirectory, () => this.journal.append(parsed));
  }

  private async residentIfValid(unrelatedSessionId?: string): Promise<OrchestratorBinding | undefined> {
    try { return await this.strigoi.bindingWithinAuthority(); }
    catch (error) { if (error instanceof StrigoiStoreError && (error.code === "STRIGOI_CORRUPT_STATE" || (error.code === "STRIGOI_SESSION_CONFLICT" && unrelatedSessionId !== undefined && error.sessionId !== unrelatedSessionId))) return undefined; throw error; }
  }
}
