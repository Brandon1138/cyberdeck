import type { ProviderId, ReasoningEffort } from "../domain/session.js";
import { capabilityModelEfforts, type ResolvedWorkerCapability } from "./worker-capabilities.js";

export interface OrchestratorCatalogEntry {
  provider: ProviderId;
  label: string;
  models: readonly string[];
  efforts: readonly (ReasoningEffort | "native-default")[];
  modelLabels?: Readonly<Record<string, string>>;
  modelEfforts?: Readonly<Record<string, readonly ReasoningEffort[]>>;
  fallbackReason?: string;
}

/** Provider launch contracts and stored choices when discovery is unavailable. */
export const ORCHESTRATOR_CATALOG: readonly OrchestratorCatalogEntry[] = [
  {
    provider: "codex",
    label: "Codex",
    models: ["gpt-5.6-sol", "gpt-5.6-terra"],
    efforts: ["native-default", "low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
  },
  {
    provider: "claude",
    label: "Claude",
    models: ["sonnet", "opus", "fable", "haiku"],
    efforts: ["native-default", "low", "medium", "high", "xhigh", "max"],
  },
  {
    // Cursor encodes effort in the model slug, so `native-default` is the only effort it can offer;
    // an explicit effort is refused by the adapter rather than silently ignored.
    provider: "cursor",
    label: "Cursor",
    models: [
      "claude-fable-5-thinking-high",
      "gpt-5.6-sol-high",
      "claude-opus-5-thinking-high",
      "kimi-k3-max",
    ],
    efforts: ["native-default"],
  },
  {
    provider: "antigravity",
    label: "Antigravity",
    models: [
      "gemini-4-neon-high",
      "gemini-4-neon-xhigh",
      "gemini-4-carbon-high",
      "gemini-4-hydrogen-high",
    ],
    efforts: ["native-default", "low", "medium", "high", "xhigh", "max"],
  },
  {
    provider: "grok",
    label: "Grok Build",
    models: [],
    efforts: ["native-default"],
  },
];

/**
 * Codex, Cursor, and Antigravity models come from discovery. Claude stays on its stored aliases.
 *
 * A live Cursor listing replaces the four stored slugs and keeps `native-default` as the only
 * effort: Cursor encodes effort in the slug, and copying a per-model effort range would offer a
 * flag the adapter refuses. Antigravity adopts its live `agy models` listing with per-model effort
 * narrowing (so an effort-suffixed slug like `gemini-4-neon-high` offers `native-default` and
 * `high` rather than contradictory flags). An omitted Cursor or Antigravity entry leaves its
 * stored slugs alone, with no failure banner, because nobody was asked.
 */
export function orchestratorCatalog(
  capabilities: readonly ResolvedWorkerCapability[] = [],
): readonly OrchestratorCatalogEntry[] {
  const codex = capabilities.find((entry) => entry.provider === "codex");
  const antigravity = capabilities.find((entry) => entry.provider === "antigravity");
  return ORCHESTRATOR_CATALOG.map((entry) => {
    if (entry.provider === "codex") {
      if (codex?.source !== "provider-query") {
        return { ...entry, fallbackReason: codex?.fallbackReason ?? "Codex model discovery is unavailable" };
      }
      return {
        ...entry,
        models: codex.models,
        modelLabels: codex.modelLabels ?? {},
        modelEfforts: Object.fromEntries(codex.models.map((model) =>
          [model, capabilityModelEfforts(codex, model)])),
      };
    }
    if (entry.provider === "cursor" || entry.provider === "grok") {
      const discovery = capabilities.find((c) => c.provider === entry.provider);
      if (discovery === undefined) return entry;
      if (discovery.source !== "provider-query") {
        return { ...entry, fallbackReason: discovery.fallbackReason ?? `${entry.label} model discovery is unavailable` };
      }
      return { ...entry, models: discovery.models, modelLabels: discovery.modelLabels ?? {},
        ...(entry.provider === "grok" ? {
          efforts: ["native-default" as const, ...discovery.efforts],
          modelEfforts: Object.fromEntries(discovery.models.map(id => [id, discovery.modelEfforts?.[id] ?? []])),
        } : {}) };
    }
    if (entry.provider === "antigravity") {
      if (antigravity === undefined) return entry;
      if (antigravity.source !== "provider-query") {
        return {
          ...entry,
          fallbackReason: antigravity.fallbackReason ?? "Antigravity model discovery is unavailable",
        };
      }
      return {
        ...entry,
        models: antigravity.models,
        modelLabels: antigravity.modelLabels ?? {},
        modelEfforts: Object.fromEntries(antigravity.models.map((model) =>
          [model, capabilityModelEfforts(antigravity, model)])),
      };
    }
    return entry;
  });
}

export function orchestratorModelEfforts(
  entry: OrchestratorCatalogEntry,
  model: string,
): readonly (ReasoningEffort | "native-default")[] {
  const supported = entry.modelEfforts?.[model];
  return supported === undefined ? entry.efforts : entry.efforts.filter((effort) =>
    effort === "native-default" || supported.includes(effort));
}
