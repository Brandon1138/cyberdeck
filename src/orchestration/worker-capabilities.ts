import type { ApprovalMode, ProviderId, ReasoningEffort, Sandbox } from "../domain/session.js";

import { PROVIDER_EXECUTION_SUPPORT, type ProviderExecutionSupport } from "../domain/execution-support.js";

export interface WorkerProviderCapability {
  provider: ProviderId;
  models: readonly string[];
  efforts: readonly ReasoningEffort[];
  approvalModes: readonly ApprovalMode[];
  /** Known refusals for host workers. Absence never grants launch permission. */
  unsupportedSandboxes?: readonly Sandbox[];
  modelIdRule: string;
  notes: readonly string[];
  /** The provider's own display name per model id, when its listing printed one. */
  modelLabels?: Readonly<Record<string, string>>;
  /**
   * The efforts one model id alone accepts, where that is narrower than `efforts`.
   *
   * `efforts` is what the provider supports across its whole line-up; this is what a single model
   * within it supports. A model absent from this map is unconstrained beyond `efforts` — absence
   * never means "no efforts", which is what an empty array here would mean.
   */
  modelEfforts?: Readonly<Record<string, readonly ReasoningEffort[]>>;
  /** What this provider can do under each executor in this build; never a live claim. */
  execution?: ProviderExecutionSupport;
}

/**
 * Where a served capability's model list came from.
 *
 * - `provider-query` — the provider's own CLI printed this list, on `observedAt`.
 * - `fallback-catalog` — the provider could not be asked, so the list below stood in. It is a
 *   record of what was true when it was written, never a claim about what the provider offers now,
 *   and every surface that renders it has to say so.
 */
export type WorkerCapabilitySource = "provider-query" | "fallback-catalog";

export interface ResolvedWorkerCapability extends WorkerProviderCapability {
  source: WorkerCapabilitySource;
  /** When the provider's listing was read. Present exactly when `source` is `provider-query`. */
  observedAt?: string;
  /** Why the provider could not be asked. Present exactly when `source` is `fallback-catalog`. */
  fallbackReason?: string;
}

/**
 * The bounded catalog an autonomous orchestrator may use for interactive workers.
 *
 * This is the **fallback**, not the authority. `WorkerCapabilityCatalog` asks each provider CLI
 * what it currently offers and serves that; these entries stand in only for a provider that cannot
 * be asked, and are served carrying `source: "fallback-catalog"` and the reason so no reader
 * mistakes a snapshot for the present tense.
 *
 * Friendly product names belong in presentation. The launch boundary receives only the exact
 * provider-native identifier advertised here; it never translates a guessed alias or silently
 * substitutes another model. Direct human starts retain the lower-level opaque model-string
 * contract, so a newly released provider model can still be tested before this catalog is updated.
 */
export const WORKER_PROVIDER_CAPABILITIES: readonly WorkerProviderCapability[] = [
  {
    provider: "codex",
    execution: PROVIDER_EXECUTION_SUPPORT.codex,
    models: ["gpt-5.6-luna", "gpt-5.6-terra", "gpt-5.6-sol", "gpt-5.3-codex-spark"],
    // `persistent` exists only where the live listing names it per model (gpt-6.3-astra onward).
    efforts: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
    // Read from `codex debug models` on 2026-08-20; a live listing replaces these pins outright.
    // Every model here is pinned because none of them listed `persistent`, which the provider-wide
    // range above now includes.
    modelEfforts: {
      "gpt-5.3-codex-spark": ["low", "medium", "high", "xhigh"],
      "gpt-5.6-luna": ["low", "medium", "high", "xhigh", "max"],
      "gpt-5.6-terra": ["low", "medium", "high", "xhigh", "max", "ultra"],
      "gpt-5.6-sol": ["low", "medium", "high", "xhigh", "max", "ultra"],
    },
    approvalModes: ["prompt", "auto"],
    modelIdRule:
      "Use the complete provider-native identifier; luna, terra, sol, and spark are labels, not launch IDs.",
    notes: [
      "Omitting model uses the provider-native default.",
      "Per-model effort ranges are a 2026-08-20 snapshot of `codex debug models`; a live listing replaces them.",
    ],
  },
  {
    provider: "claude",
    execution: PROVIDER_EXECUTION_SUPPORT.claude,
    models: ["haiku", "sonnet", "opus", "fable"],
    efforts: ["low", "medium", "high", "xhigh", "max"],
    approvalModes: ["auto"],
    modelIdRule: "haiku, sonnet, opus, and fable are provider-native Claude aliases.",
    notes: [
      "Claude uses native Auto only. Default workspace-write. Read-only requires an OrbStack worker with a read-only workspace mount.",
      "Fable requires the operator-controlled worker.start.fable grant for autonomous delegation.",
      "An explicit model is required.",
    ],
  },
  {
    provider: "cursor",
    execution: PROVIDER_EXECUTION_SUPPORT.cursor,
    models: [
      "composer-2.5",
      "gpt-5.6-luna-low",
      "gpt-5.6-luna-medium",
      "gpt-5.6-luna-high",
      "gpt-5.6-luna-xhigh",
      "gpt-5.6-terra-low",
      "gpt-5.6-terra-medium",
      "gpt-5.6-terra-high",
      "gpt-5.6-terra-xhigh",
      "gpt-5.6-sol-low",
      "gpt-5.6-sol-medium",
      "gpt-5.6-sol-high",
      "gpt-5.6-sol-xhigh",
      "claude-sonnet-5-low",
      "claude-sonnet-5-medium",
      "claude-sonnet-5-high",
      "claude-sonnet-5-xhigh",
      "claude-opus-5-low",
      "claude-opus-5-medium",
      "claude-opus-5-high",
      // Non-thinking Opus 5 has no xhigh slug, so the thinking variant is the deliberate xhigh rung.
      "claude-opus-5-thinking-xhigh",
      "claude-fable-5-low",
      "claude-fable-5-medium",
      "claude-fable-5-high",
      "kimi-k2.7-code",
      "kimi-k3-max",
      "glm-5.2-high",
      "cursor-grok-4.5-high",
    ],
    efforts: [],
    approvalModes: ["auto"],
    modelIdRule:
      "Use the exact Cursor model slug; effort is encoded in the slug suffix and Cursor exposes no separate effort flag or bracket override.",
    notes: [
      "A Cursor Fable slug requires the operator-controlled worker.start.fable grant; every other slug here needs no grant beyond worker.start.",
      "Standard orchestrator workers require workspace-write and automatic approval. Use the Scout profile for managed read-only inspection.",
      "Standard interactive auto mode is verified post-launch through Composer /run-everything.",
      "Scout profile uses operator-granted one-shot --print stream-json transport; no effort flag.",
    ],
  },
  {
    provider: "antigravity",
    execution: PROVIDER_EXECUTION_SUPPORT.antigravity,
    // Both high-effort IDs were returned by the 2026-12-21 AGY provider query.
    // Keep them available in the explicitly labelled fallback during a listing outage.
    models: ["gemini-3.6-flash-low", "gemini-3.6-flash-medium", "gemini-3.6-flash-high",
      "gemini-4-neon-high", "claude-opus-5-5-high"],
    efforts: ["low", "medium", "high", "xhigh", "max"],
    approvalModes: ["prompt"],
    modelIdRule: "Use the exact provider ID. When it ends in an effort, only that effort matches. Unsuffixed IDs can keep the provider default.",
    notes: [
      "Interactive Antigravity uses native Auto with a terminal sandbox. Choose approvalMode prompt. In workspace-write, edits and commands require review. Read-only sessions deny both.",
      "Use only the worker cwd. Headless edits, extra writable roots and automatic approval are unsupported.",
      "Cyberdeck trusts only the exact authorized worker cwd before launch.",
      "Workspace trust never enables dangerously-skip-permissions.",
    ],
  },
  {
    provider: "grok",
    execution: PROVIDER_EXECUTION_SUPPORT.grok,
    models: [],
    efforts: [],
    approvalModes: ["prompt"],
    modelIdRule: "Select an exact live Grok Build ID. Omit effort for the native default or choose a value listed for this exact model.",
    notes: [
      "Use grok for Grok Build. Cursor pins and Scout grants do not transfer.",
      "Delegating a Fable worker requires the operator-controlled worker.start.fable grant.",
      "Host only. Interactive approval and one workspace are required. No guessed models during a listing outage.",
      "Read-only requires Ask mode. The sandbox permits reads outside the workspace, plus temporary and provider state writes. Workspace edits can proceed without a prompt.",
    ],
  },
] as const;

export function workerProviderCapability<T extends WorkerProviderCapability>(
  provider: string,
  capabilities: readonly T[],
): T | undefined;
export function workerProviderCapability(provider: string): WorkerProviderCapability | undefined;
export function workerProviderCapability(
  provider: string,
  capabilities: readonly WorkerProviderCapability[] = WORKER_PROVIDER_CAPABILITIES,
): WorkerProviderCapability | undefined {
  return capabilities.find((entry) => entry.provider === provider);
}

/**
 * The static catalog, served as what it is: a stand-in for providers that could not be asked.
 *
 * `reason` is quoted verbatim to every reader, so it has to say why the query did not happen —
 * "the broker is unreachable", "this CLI advertises no listing command" — rather than merely that
 * something failed.
 */
export function fallbackWorkerCapabilities(
  reason: string,
  provider?: string,
): ResolvedWorkerCapability[] {
  return WORKER_PROVIDER_CAPABILITIES
    .filter((entry) => provider === undefined || entry.provider === provider)
    .map((entry) => ({ ...entry, source: "fallback-catalog", fallbackReason: reason }));
}

export interface ReadWorkerCapabilitiesInput {
  provider?: string;
  brokerUnavailable?: string;
  requestCapabilities?: (provider?: string) => Promise<ResolvedWorkerCapability[]>;
}

/**
 * Reads live worker capabilities when available and names the stored catalog as fallback when not.
 * Caller supplies capability reader as a callback; this use case has no transport dependency.
 */
export async function readWorkerCapabilities(
  input: ReadWorkerCapabilitiesInput,
): Promise<ResolvedWorkerCapability[]> {
  if (input.requestCapabilities === undefined) {
    return fallbackWorkerCapabilities(
      input.brokerUnavailable
        ?? "the Cyberdeck broker is unreachable, so the provider CLIs could not be queried",
      input.provider,
    );
  }
  try {
    return await input.requestCapabilities(input.provider);
  } catch (error) {
    return fallbackWorkerCapabilities(
      `the broker could not serve provider capabilities: ${error instanceof Error ? error.message : String(error)}`,
      input.provider,
    );
  }
}

/**
 * The efforts a specific model may be launched with.
 *
 * A provider that encodes effort in the slug has already answered the question: `agy models` prints
 * `gemini-3.6-flash-high`, and pairing that id with `low` is a launch nobody asked for. So a slug
 * ending in one of the provider's own effort words offers that effort and no other, and a provider
 * with no separate effort flag offers none at all. Everything else keeps the provider's full list.
 */
export function capabilityModelEfforts(
  capability: WorkerProviderCapability,
  model: string,
): readonly ReasoningEffort[] {
  // A provider that named this model's own range answered the question outright, so it is preferred
  // over reading the range back out of the slug — `gpt-5.3-codex-spark` spells no effort at all.
  const named = capability.modelEfforts?.[model];
  if (named !== undefined) return named;
  if (capability.provider === "grok") return [];
  const suffix = capability.efforts.find((effort) => model.endsWith(`-${effort}`));
  return suffix === undefined ? capability.efforts : [suffix];
}

export type WorkerSelectionValidation =
  | { ok: true }
  | {
      ok: false;
      code:
        | "MODEL_ID_NOT_CANONICAL"
        | "PROVIDER_SANDBOX_UNSUPPORTED"
        | "MODEL_NOT_ADVERTISED"
        | "EFFORT_NOT_SUPPORTED"
        | "MODEL_EFFORT_MISMATCH"
        | "APPROVAL_MODE_NOT_SUPPORTED";
      message: string;
    };

/**
 * Whether a selection may be launched, judged against the capabilities actually being advertised.
 *
 * `capabilities` defaults to the static catalog so a caller with nothing to resolve against keeps
 * working, but the broker passes the resolved set: a Fleet composer offering a model the provider
 * just added must not be refused here for not appearing in a list written months ago.
 */
export function validateWorkerSelection(input: {
  provider: ProviderId;
  sandbox?: Sandbox;
  model?: string;
  effort?: ReasoningEffort;
  approvalMode?: ApprovalMode;
}, capabilities: readonly WorkerProviderCapability[] = WORKER_PROVIDER_CAPABILITIES): WorkerSelectionValidation {
  const capability = workerProviderCapability(input.provider, capabilities);
  if (capability === undefined) {
    return {
      ok: false,
      code: "MODEL_NOT_ADVERTISED",
      message: `Provider ${input.provider} has no advertised autonomous-worker capability`,
    };
  }

  if (input.sandbox !== undefined && capability.unsupportedSandboxes?.includes(input.sandbox)) {
    return {
      ok: false,
      code: "PROVIDER_SANDBOX_UNSUPPORTED",
      message: `Provider ${input.provider} does not support sandbox ${input.sandbox} for workers. Changing models or effort cannot enable it.`,
    };
  }

  if (input.provider === "codex" && input.model !== undefined) {
    const canonical = ({
      luna: "gpt-5.6-luna",
      terra: "gpt-5.6-terra",
      sol: "gpt-5.6-sol",
      spark: "gpt-5.3-codex-spark",
    } as const)[input.model as "luna" | "terra" | "sol" | "spark"];
    if (canonical !== undefined) {
      return {
        ok: false,
        code: "MODEL_ID_NOT_CANONICAL",
        message: `Codex model label ${input.model} is not a launch ID; use ${canonical}`,
      };
    }
  }

  if (input.provider === "antigravity" && input.model === "gemini-3.6-flash") {
    return {
      ok: false,
      code: "MODEL_ID_NOT_CANONICAL",
      message: "Antigravity model gemini-3.6-flash is incomplete; use gemini-3.6-flash-low, gemini-3.6-flash-medium, or gemini-3.6-flash-high",
    };
  }

  if (input.provider === "grok" && !input.model) {
    return { ok: false, code: "MODEL_NOT_ADVERTISED", message: "Choose an exact Grok Build model from cyberdeck_provider_capabilities" };
  }
  if (input.model !== undefined && !capability.models.includes(input.model)) {
    return {
      ok: false,
      code: "MODEL_NOT_ADVERTISED",
      message: `${input.model} is not advertised for autonomous ${input.provider} workers; use one of: ${advertisedModels(capability)}`,
    };
  }

  if (input.provider === "grok" && input.effort !== undefined &&
      (!input.model || !capability.modelEfforts?.[input.model])) {
    return { ok: false, code: "EFFORT_NOT_SUPPORTED", message: "Grok Build requires an effort range for this exact model." };
  }
  if (input.effort !== undefined && !capability.efforts.includes(input.effort)) {
    const supported = capability.efforts.length === 0 ? "no separate effort values" : capability.efforts.join(", ");
    return {
      ok: false,
      code: "EFFORT_NOT_SUPPORTED",
      message: `${input.provider} does not support worker effort ${input.effort}; supported: ${supported}`,
    };
  }

  if (input.approvalMode !== undefined && !capability.approvalModes.includes(input.approvalMode)) {
    return {
      ok: false,
      code: "APPROVAL_MODE_NOT_SUPPORTED",
      message: `${input.provider} does not support worker approval mode ${input.approvalMode}; supported: ${capability.approvalModes.join(", ")}`,
    };
  }

  // A model the provider gave its own effort range is judged against that range, not the provider's
  // whole line-up: codex reaches ultra, gpt-5.3-codex-spark stops at xhigh, and offering the model
  // while accepting an effort it does not have is a launch that fails at the CLI instead of here.
  if (input.model !== undefined && input.effort !== undefined) {
    const modelEfforts = capability.modelEfforts?.[input.model];
    if (modelEfforts !== undefined && !modelEfforts.includes(input.effort)) {
      return modelEfforts.length === 0
        ? {
          ok: false,
          code: "EFFORT_NOT_SUPPORTED",
          message: `${input.provider} model ${input.model} supports no separate effort values`,
        }
        : {
          ok: false,
          code: "MODEL_EFFORT_MISMATCH",
          message: `${input.provider} model ${input.model} does not support effort ${input.effort}; ${input.model} supports: ${modelEfforts.join(", ")}`,
        };
    }
  }

  // A slug that names its own effort has already chosen one, so a second, different effort is a
  // contradiction rather than a refinement. Slugs that name none are unconstrained here.
  if (input.provider !== "grok" && input.model !== undefined && input.effort !== undefined) {
    const slugEffort = capability.efforts.find((effort) => input.model!.endsWith(`-${effort}`));
    if (slugEffort !== undefined && slugEffort !== input.effort) {
      return {
        ok: false,
        code: "MODEL_EFFORT_MISMATCH",
        message: `${input.provider} model ${input.model} names effort ${slugEffort}, not ${input.effort}; pass the matching effort or a slug for ${input.effort}`,
      };
    }
  }

  return { ok: true };
}

/**
 * The advertised set, bounded. A provider listing runs to a couple of hundred slugs, and a refusal
 * that pastes all of them is a refusal nobody reads to the end of.
 */
const ADVERTISED_MODELS_IN_MESSAGE = 12;

function advertisedModels(capability: WorkerProviderCapability): string {
  const shown = capability.models.slice(0, ADVERTISED_MODELS_IN_MESSAGE).join(", ");
  const remaining = capability.models.length - ADVERTISED_MODELS_IN_MESSAGE;
  return remaining > 0
    ? `${shown} (and ${remaining} more; call cyberdeck_provider_capabilities for the full list)`
    : shown;
}
