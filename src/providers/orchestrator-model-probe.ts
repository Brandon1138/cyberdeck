import type { ProviderId } from "../domain/session.js";
import {
  CliProviderModelProbe,
  type ProviderModelListing,
  type ProviderModelProbe,
} from "../orchestration/worker-capability-catalog.js";
import { CodexOrchestratorModelProbe } from "./codex-orchestrator-model-probe.js";

/**
 * Orchestrator model discovery for the providers that can host an Orc and can be asked.
 *
 * Codex stays on its first-party probe, because a worker listing may be routed through a proxy.
 * Cursor (`agent models`) and Antigravity (`agy models`) share the CLI listing parser workers use.
 * Claude has no listing command, so it is never spawned.
 */
export class OrchestratorModelProbe implements ProviderModelProbe {
  private readonly codexProbe: ProviderModelProbe;
  private readonly cliProbe: ProviderModelProbe;

  constructor(
    codexProbe?: ProviderModelProbe,
    cliProbe?: ProviderModelProbe,
  ) {
    this.codexProbe = codexProbe ?? new CodexOrchestratorModelProbe();
    this.cliProbe = cliProbe ?? new CliProviderModelProbe();
  }

  async list(provider: ProviderId): Promise<ProviderModelListing> {
    if (provider === "codex") return this.codexProbe.list(provider);
    if (provider === "grok" || provider === "cursor" || provider === "antigravity") return this.cliProbe.list(provider);
    return { unavailable: `${provider} has no orchestrator model discovery` };
  }
}
