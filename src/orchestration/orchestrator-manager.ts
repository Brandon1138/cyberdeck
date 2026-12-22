import { randomUUID } from "node:crypto";
import {
  CavemanWorkersRequestSchema,
  CreateOrchestratorRequestSchema,
  CreatePeerOrchestratorRequestSchema,
  EnsureOrchestratorRequestSchema,
  FableWorkersRequestSchema,
  ORCHESTRATOR_GRANT_CAPABILITIES,
  PeerCreateRequestSchema,
  orchestratorKey,
  peerOrchestratorKey,
  type CavemanWorkersRequest,
  type CavemanWorkersResult,
  type CreateOrchestratorRequest,
  type CreatePeerOrchestratorRequest,
  type EnsureOrchestratorRequest,
  type FableWorkersRequest,
  type FableWorkersResult,
  type PeerCreateRequest,
  type PeerCreateResult,
  type OrchestratorBinding,
  type OrchestratorGrantToggleRequest,
  type OrchestratorGrantToggleResult,
  type OrchestratorScope,
  type ResetOrchestratorRequest,
} from "../domain/orchestrator.js";
import type { CyberdeckCapability } from "../domain/capability.js";
import type { ProviderId, SessionRecord } from "../domain/session.js";
import { orchestratorLaunchBinding, prepareOrchestratorLaunch } from "./orchestrator-launch-policy.js";
import { latestAstraModel, STRIGOI_LATEST_ASTRA, type StrigoiSelection } from "../domain/strigoi.js";
import type {
  OrchestratorBindingRepository,
  ProviderPermissionPreferenceReader,
  WorkerPreferenceRepository,
} from "./persistence-ports.js";
import { ORCHESTRATOR_CATALOG, orchestratorCatalog, orchestratorModelEfforts, type OrchestratorCatalogEntry } from "./orchestrator-catalog.js";
import { fallbackWorkerCapabilities, type ResolvedWorkerCapability } from "./worker-capabilities.js";
import type {
  SessionLookupPort,
  SessionResumePort,
  SessionStartPort,
  PeerStartupInstruction,
} from "./session/session-ports.js";
export type { PeerStartupInstruction } from "./session/session-ports.js";

export interface OrchestratorManagerResult {
  binding: OrchestratorBinding;
  session: SessionRecord;
  created: boolean;
  /**
   * Capabilities the resolved permission mode could not deliver.
   */
  warnings?: string[];
}

export interface OrchestratorResetResult {
  key: string;
  reset: boolean;
  sessionId?: string;
}

export interface OrchestratorSessionResetResult {
  reset: boolean;
  key?: string;
}

type BoundOrchestratorRequest = EnsureOrchestratorRequest & {
  provider: CreateOrchestratorRequest["provider"];
};

/** Internal activation callback; the service refreshes policy and the inherited grant here. */
export type PeerLaunchAdmission = <T>(apply: (capabilities: readonly CyberdeckCapability[]) => Promise<T>) => Promise<T>;

/** What a peer made by an orchestrator carries beyond Fleet's own `create`: lineage and a bounded grant. */
interface PeerOrigin {
  createdBy: { sessionId: string };
  capabilities: readonly CyberdeckCapability[];
  name?: string;
  startup?: PeerStartupInstruction;
  admission?: PeerLaunchAdmission;
}

export class OrchestratorManager {
  constructor(
    private readonly registry: SessionLookupPort & SessionStartPort & SessionResumePort,
    private readonly store: OrchestratorBindingRepository & { strigoi?: import("./strigoi-ports.js").StrigoiRepository },
    private readonly workerPreferences?: WorkerPreferenceRepository,
    private readonly providerPermissions?: ProviderPermissionPreferenceReader,
    private readonly readCapabilities?: (provider: ProviderId) => Promise<ResolvedWorkerCapability[]>,
    private readonly observeBindingSession?: (binding: OrchestratorBinding, session?: SessionRecord) => Promise<void>,
    private readonly observeBindingRemoval?: (binding: OrchestratorBinding) => Promise<void>,
  ) {}

  async ensure(input: EnsureOrchestratorRequest): Promise<OrchestratorManagerResult> {
    const request = EnsureOrchestratorRequestSchema.parse(input);
    const scope: OrchestratorScope = request.scope === "fleet"
      ? { kind: "fleet" }
      : { kind: "workspace", cwd: request.cwd };
    const key = orchestratorKey(scope);
    const existing = await this.store.get(key);
    const effectiveProvider = request.provider ?? existing?.provider;
    if (effectiveProvider !== undefined) assertMcpCapableProvider(effectiveProvider);
    if (existing !== undefined && request.provider === undefined) {
      const session = await this.resumeExisting(existing);
      if (session === undefined) {
        throw Object.assign(
          new Error("The configured orchestrator is not owned by this broker; choose its provider again"),
          { code: "ORCHESTRATOR_REBIND_REQUIRED" },
        );
      }
      return { binding: existing, session, created: false };
    }
    if (request.provider === undefined) {
      throw Object.assign(
        new Error("No orchestrator is configured for this scope; name an explicit provider"),
        { code: "ORCHESTRATOR_PROVIDER_REQUIRED" },
      );
    }
    if (
      existing !== undefined
      && existing.provider === request.provider
      && existing.model === request.model
      && existing.effort === request.effort
    ) {
      const session = await this.resumeExisting(existing);
      if (session !== undefined) return { binding: existing, session, created: false };
    } else if (existing !== undefined && this.isActive(existing.sessionId)) {
      throw Object.assign(
        new Error(
          `Orchestrator ${existing.sessionId} is active; stop it before rebinding this scope`,
        ),
        { code: "ORCHESTRATOR_ACTIVE_REBIND_REFUSED" },
      );
    }

    return this.createBound(request as BoundOrchestratorRequest, scope, false, existing);
  }

  /** Always creates a distinct bound peer; it never consults or replaces the scope's primary binding. */
  async create(input: CreateOrchestratorRequest): Promise<OrchestratorManagerResult> {
    const request = CreateOrchestratorRequestSchema.parse(input);
    return this.createValidatedPeer(request);
  }

  /**
   * A peer another orchestrator asked for. Same validation and launch as Fleet's `create`; the
   * differences are the binding's lineage and a grant the caller derived (`peerGrantCapabilities`)
   * instead of the full default list. Policy — who may ask, for what scope, how many — is the
   * peer service's; this only records what it decided.
   */
  async createPeer(input: CreatePeerOrchestratorRequest, startup?: PeerStartupInstruction, admission?: PeerLaunchAdmission): Promise<OrchestratorManagerResult> {
    const { createdBy, capabilities, name, ...request } = CreatePeerOrchestratorRequestSchema.parse(input);
    return this.createValidatedPeer(request, {
      createdBy,
      capabilities,
      ...(admission === undefined ? {} : { admission }),
      ...(name === undefined ? {} : { name }),
      ...(startup === undefined ? {} : { startup }),
    });
  }

  private async createValidatedPeer(
    request: CreateOrchestratorRequest,
    origin?: PeerOrigin,
  ): Promise<OrchestratorManagerResult> {
    validateCreateSelection(request, orchestratorCatalog(await this.capabilities()));
    const scope: OrchestratorScope = request.scope === "fleet"
      ? { kind: "fleet" }
      : { kind: "workspace", cwd: request.cwd };
    return this.createBound(request, scope, true, undefined, origin);
  }

  /** Fleet and creation share discovery. Claude only exposes static aliases. */
  async capabilities(): Promise<ResolvedWorkerCapability[]> {
    const claude = fallbackWorkerCapabilities("Claude has no model-listing command", "claude");
    if (this.readCapabilities === undefined) {
      return [
        ...fallbackWorkerCapabilities("Codex orchestrator discovery is unavailable", "codex"),
        ...claude,
        ...fallbackWorkerCapabilities("Grok Build orchestrator discovery is unavailable", "grok"),
        ...fallbackWorkerCapabilities("Cursor orchestrator discovery is unavailable", "cursor"),
        ...fallbackWorkerCapabilities("Antigravity orchestrator discovery is unavailable", "antigravity"),
      ];
    }
    const [codex, cursor, antigravity, grok] = await Promise.all([
      this.readCapabilities("codex"), this.readCapabilities("cursor"), this.readCapabilities("antigravity"), this.readCapabilities("grok"),
    ]);
    return [...codex, ...claude, ...cursor, ...antigravity, ...grok];
  }

  /**
   * Persist the binding at activation, after preparation and before the process can act.
   * The internal admission callback refreshes the peer grant and encloses activation/spawn,
   * while discovery and provider initialization stay outside it. If launch subsequently
   * fails, restore exactly the previous binding rather than leave an unauthorized session.
   */
  private async createBound(
    request: BoundOrchestratorRequest,
    scope: OrchestratorScope,
    peer: boolean,
    previous?: OrchestratorBinding,
    origin?: PeerOrigin,
  ): Promise<OrchestratorManagerResult> {
    let capabilities = origin?.capabilities ?? ORCHESTRATOR_GRANT_CAPABILITIES;
    const { request: launchRequest, warnings } = await prepareOrchestratorLaunch(request, scope, this.providerPermissions, capabilities, origin?.name);
    if (request.projectRoot !== undefined) launchRequest.projectRoot = request.projectRoot;
    const primaryKey = orchestratorKey(scope);
    let binding: OrchestratorBinding | undefined;
    let session: SessionRecord;
    try {
      session = await this.registry.start(launchRequest, origin?.startup?.native === false ? undefined : origin?.startup?.message, async (started) => {
        binding = {
          ...orchestratorLaunchBinding(launchRequest, scope, started, peer ? peerOrchestratorKey(primaryKey, started.id) : primaryKey, peer ? "peer" : "primary", capabilities),
          ...(origin === undefined ? {} : { createdBy: origin.createdBy }),
          ...(origin?.startup === undefined ? {} : { initialInstructionId: origin.startup.id }),
        };
        await this.store.put(binding);
        await this.observeBindingSession?.(binding, started);
        await origin?.startup?.prepare(started);
      }, origin?.startup?.native === false ? undefined : origin?.startup?.id,
      origin?.admission === undefined ? undefined : (apply) => origin.admission!(async (current) => {
        capabilities = current;
        return apply();
      }));
    } catch (error) {
      if (binding !== undefined) {
        try { await this.observeBindingSession?.(binding); }
        finally { await this.restoreBinding(binding.key, previous, error); }
      }
      throw error;
    }
    if (binding === undefined) {
      throw new Error(`Orchestrator session ${session.id} started without persisting its binding`);
    }
    return {
      binding,
      session,
      created: true,
      ...(warnings.length === 0 ? {} : { warnings }),
    };
  }

  /** Undo a binding written during a start that then failed, back to whatever preceded it. */
  private async restoreBinding(
    key: string,
    previous: OrchestratorBinding | undefined,
    cause: unknown,
  ): Promise<void> {
    try {
      if (previous === undefined) await this.store.reset(key);
      else await this.store.put(previous);
    } catch (cleanupError) {
      throw addCleanupContext(cause, cleanupError, `restore the orchestrator binding for ${key}`);
    }
  }

  /** Internal resident preparation; uses the same live selection and permission policy as a regular Orc. */
  async validateResidentSelection(selection: StrigoiSelection): Promise<void> {
    await this.resolveResidentSelection(selection);
  }

  async prepareResident(selection: StrigoiSelection) {
    const resolved = await this.resolveResidentSelection(selection);
    return prepareOrchestratorLaunch(resolved, { kind: "fleet" }, this.providerPermissions, undefined, "Strigoi");
  }

  /** The concrete selection a resident launch uses: `latest-astra` becomes today's newest Astra. */
  private async resolveResidentSelection(selection: StrigoiSelection): Promise<StrigoiSelection> {
    const catalog = orchestratorCatalog(await this.capabilities());
    let resolved = selection;
    if (selection.model === STRIGOI_LATEST_ASTRA) {
      const codex = catalog.find((entry) => entry.provider === "codex");
      const model = latestAstraModel(codex?.models ?? []);
      if (model === undefined) {
        throw Object.assign(
          new Error(`No Astra model is available to resolve ${STRIGOI_LATEST_ASTRA}${codex?.fallbackReason ? `: ${codex.fallbackReason}` : ""}`),
          { code: "ORCHESTRATOR_SELECTION_UNSUPPORTED" },
        );
      }
      resolved = { ...selection, model };
    }
    validateCreateSelection({ ...resolved, scope: "fleet" }, catalog);
    return resolved;
  }

  async observeResident(binding: OrchestratorBinding, session: SessionRecord): Promise<void> {
    await this.observeBindingSession?.(binding, session);
  }

  async get(cwd: string, scopeKind: "workspace" | "fleet"): Promise<OrchestratorManagerResult | undefined> {
    const scope: OrchestratorScope = scopeKind === "fleet" ? { kind: "fleet" } : { kind: "workspace", cwd };
    const binding = await this.store.get(orchestratorKey(scope));
    if (binding === undefined) return undefined;
    const session = await this.resumeExisting(binding);
    return session === undefined ? undefined : { binding, session, created: false };
  }

  /** Operator-owned durable control over whether this binding may start Fable workers. */
  async fableWorkers(input: FableWorkersRequest): Promise<FableWorkersResult> {
    return this.toggleGrantCapability(
      "worker.start.fable",
      FableWorkersRequestSchema.parse(input),
    );
  }

  /** Whether the scope's primary may create peer orchestrators; on by default for new bindings. */
  async peerCreate(input: PeerCreateRequest): Promise<PeerCreateResult> {
    return this.toggleGrantCapability(
      "orchestrator.create",
      PeerCreateRequestSchema.parse(input),
    );
  }

  /**
   * Read or rewrite one delegation capability on the scope's primary binding.
   *
   * The grant is the durable record, so a toggle survives broker restarts and applies to the exact
   * scope the operator named. Every per-capability command shares this path so a new grant cannot
   * acquire subtly different scope, persistence, or unconfigured-binding behavior.
   */
  private async toggleGrantCapability(
    capability: Extract<CyberdeckCapability, `worker.start.${string}` | "orchestrator.create">,
    request: OrchestratorGrantToggleRequest,
  ): Promise<OrchestratorGrantToggleResult> {
    const apply = async () => {
      const scope: OrchestratorScope = request.scope === "fleet"
        ? { kind: "fleet" }
        : { kind: "workspace", cwd: request.cwd };
      const binding = request.sessionId ? await this.store.findBySessionId(request.sessionId) : await this.store.get(orchestratorKey(scope));
      const key = binding?.key ?? orchestratorKey(scope);
      if (request.sessionId && !binding) throw new Error("ORCHESTRATOR_TARGET_STALE");
      if (binding === undefined) {
        if (request.enabled !== undefined) {
          throw Object.assign(
            new Error(`No orchestrator binding exists for ${key}; choose an orchestrator first`),
            { code: "ORCHESTRATOR_NOT_CONFIGURED" },
          );
        }
        return { key, configured: false, enabled: false };
      }

      const enabled = binding.grant.capabilities.includes(capability);
      if (request.enabled === undefined || request.enabled === enabled) {
        return { key, configured: true, enabled, sessionId: binding.sessionId };
      }

      const capabilities = request.enabled
        ? [...binding.grant.capabilities, capability]
        : binding.grant.capabilities.filter((entry) => entry !== capability);
      const updated: OrchestratorBinding = {
        ...binding,
        grant: { ...binding.grant, capabilities },
        updatedAt: new Date().toISOString(),
      };
      if (binding.kind === "resident") {
        const resident = this.store.strigoi;
        if (!resident) throw new Error("STRIGOI_UNAVAILABLE");
        const state = await resident.read();
        if (state.activeBinding?.sessionId !== binding.sessionId) throw new Error("STRIGOI_STALE_INCARNATION");
        await resident.compareAndSwap(state.revision, `grant:${randomUUID()}`, { ...state, activeBinding: updated, revision: state.revision + 1, updatedAt: updated.updatedAt });
      } else await this.store.put(updated);
      return {
        key,
        configured: true,
        enabled: request.enabled,
        sessionId: binding.sessionId,
      };
    };
    return this.store.withAuthority ? this.store.withAuthority(apply) : apply();
  }

  /**
   * Operator-owned box default for Caveman communication in subsequently started *orchestrator*
   * workers. Composer-launched workers (Fleet's manual `session.start`/`session.startWithPrompt`)
   * never read this default; they are always eloquent (MIK-79).
   */
  async cavemanWorkers(input: CavemanWorkersRequest): Promise<CavemanWorkersResult> {
    const request = CavemanWorkersRequestSchema.parse(input);
    const preferences = this.requireWorkerPreferences();
    const current = await preferences.get();
    if (request.enabled === undefined || request.enabled === current.caveman) {
      return { scope: "box", enabled: current.caveman };
    }
    const updated = await preferences.set({ ...current, caveman: request.enabled });
    return { scope: "box", enabled: updated.caveman };
  }

  /** Resolve the current box default to snapshot into a newly started worker. */
  async workerMode(): Promise<"caveman" | "normal"> {
    return (await this.requireWorkerPreferences().get()).caveman ? "caveman" : "normal";
  }

  async reset(input: ResetOrchestratorRequest): Promise<OrchestratorResetResult> {
    const scope: OrchestratorScope = input.scope === "fleet"
      ? { kind: "fleet" }
      : { kind: "workspace", cwd: input.cwd };
    const binding = input.sessionId ? await this.store.findBySessionId(input.sessionId) : await this.store.get(orchestratorKey(scope));
    const key = binding?.key ?? orchestratorKey(scope);
    if (input.sessionId && !binding) throw new Error("ORCHESTRATOR_TARGET_STALE");
    if (binding?.kind === "resident") throw new Error("STRIGOI_EVIDENCE_REFERENCED: use strigoi disable; retained continuity cannot be reset");
    if (binding === undefined) return { key, reset: false };
    if (this.isActive(binding.sessionId)) {
      throw Object.assign(
        new Error(
          `Orchestrator ${binding.sessionId} is active; run \`cyberdeck stop ${binding.sessionId}\` before resetting its binding`,
        ),
        { code: "ORCHESTRATOR_ACTIVE_RESET_REFUSED" },
      );
    }
    await this.store.reset(key);
    await this.observeBindingRemoval?.(binding);
    return { key, reset: true, sessionId: binding.sessionId };
  }

  /** Clear a binding as the final durable step before its terminal session record is deleted. */
  async resetSessionBinding(sessionId: string): Promise<OrchestratorSessionResetResult> {
    const binding = await this.store.findBySessionId(sessionId);
    if (binding === undefined) return { reset: false };
    if (binding.kind === "resident") throw new Error("STRIGOI_EVIDENCE_REFERENCED: use strigoi disable; retained continuity cannot be reset");
    await this.store.reset(binding.key);
    await this.observeBindingRemoval?.(binding);
    return { reset: true, key: binding.key };
  }

  private async resumeExisting(binding: OrchestratorBinding): Promise<SessionRecord | undefined> {
    assertMcpCapableProvider(binding.provider);
    try {
      const session = this.registry.get(binding.sessionId);
      if (session.executionState === "active" || session.executionState === "starting") return session;
      return await this.registry.resume(binding.sessionId);
    } catch (error) {
      if (isRecoverableResumeError(error)) return undefined;
      throw error;
    }
  }

  private isActive(sessionId: string): boolean {
    try {
      const session = this.registry.get(sessionId);
      return session.executionState === "active" || session.executionState === "starting";
    } catch {
      return false;
    }
  }

  private requireWorkerPreferences(): WorkerPreferenceRepository {
    if (this.workerPreferences === undefined) {
      throw Object.assign(new Error("Worker preferences are not available"), { code: "METHOD_NOT_FOUND" });
    }
    return this.workerPreferences;
  }
}

/** Single source of truth for which providers can host the Cyberdeck MCP server. */
function supportsMcpOrchestration(provider: ProviderId): boolean {
  return ORCHESTRATOR_CATALOG.some((entry) => entry.provider === provider);
}

/** Refuse inert orchestrators before any registry get, resume, or start. */
function assertMcpCapableProvider(provider: ProviderId): void {
  if (supportsMcpOrchestration(provider)) return;
  throw Object.assign(
    new Error(
      `Orchestrator provider ${provider} cannot receive the Cyberdeck MCP server; its adapter has no supported MCP surface`,
    ),
    { code: "ORCHESTRATOR_PROVIDER_UNSUPPORTED" },
  );
}

function isRecoverableResumeError(error: unknown): boolean {
  if (!(error instanceof Error) || !("code" in error)) return false;
  return error.code === "SESSION_NOT_FOUND" || error.code === "SESSION_RESUME_UNAVAILABLE";
}

function validateCreateSelection(request: CreateOrchestratorRequest, catalog: readonly OrchestratorCatalogEntry[]): void {
  const provider = catalog.find((entry) => entry.provider === request.provider);
  if (provider === undefined || !provider.models.includes(request.model)) {
    throw Object.assign(
      new Error(`Unsupported orchestrator selection: ${request.provider}:${request.model}`),
      { code: "ORCHESTRATOR_SELECTION_UNSUPPORTED" },
    );
  }
  const effort = request.effort ?? "native-default";
  if (!orchestratorModelEfforts(provider, request.model).includes(effort)) {
    throw Object.assign(
      new Error(`${request.provider}:${request.model} does not support ${effort} effort`),
      { code: "ORCHESTRATOR_SELECTION_UNSUPPORTED" },
    );
  }
}

function addCleanupContext(primary: unknown, cleanup: unknown, action: string): Error {
  const primaryError = primary instanceof Error ? primary : new Error(String(primary));
  const cleanupMessage = cleanup instanceof Error ? cleanup.message : String(cleanup);
  return new Error(`${primaryError.message}; cleanup also failed to ${action}: ${cleanupMessage}`, {
    cause: primaryError,
  });
}
