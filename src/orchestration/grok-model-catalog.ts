import { ReasoningEffortSchema, type ReasoningEffort } from "../domain/session.js";
import type { ProviderModel } from "./worker-capability-catalog.js";

// Only initialize. No session/new, user turn, extra MCP server or model selection.
export const GROK_CATALOG_ARGS = [
  "--sandbox", "read-only", "--permission-mode", "default", "--no-memory", "--no-subagents",
  "agent", "--no-leader", "stdio",
] as const;
export const GROK_INITIALIZE = JSON.stringify({
  jsonrpc: "2.0", id: 1, method: "initialize", params: {
    protocolVersion: 1, clientCapabilities: {}, clientInfo: { name: "cyberdeck", version: "1" },
  },
}) + "\n";

/** Match the host's discovery context without passing unrelated application credentials. */
export function grokListingEnvironment(source: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {
    GROK_REMOTE_CONTROL: "0", GROK_DISABLE_AUTOUPDATER: "1",
    GROK_CURSOR_HOOKS_ENABLED: "0", GROK_CLAUDE_HOOKS_ENABLED: "0",
    GROK_CURSOR_MCPS_ENABLED: "0", GROK_CLAUDE_MCPS_ENABLED: "0",
  };
  for (const key of ["HOME", "PATH", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR",
    "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"]) {
    if (source[key] !== undefined) env[key] = source[key];
  }
  return env;
}

type Packet = Record<string, unknown>;
const object = (o: unknown): o is Packet => !!o && typeof o === "object" && !Array.isArray(o);

/** Never use a default alias or infer a model's choices from its siblings. */
export function grokModelCatalog(output: string): ProviderModel[] {
  let reply: Packet | undefined;
  try {
    for (const line of output.split("\n")) {
      if (!line.trim()) continue;
      const frame: unknown = JSON.parse(line);
      if (!object(frame) || frame["id"] !== 1) continue;
      if (reply || frame["jsonrpc"] !== "2.0" || frame["error"] !== undefined || !object(frame["result"])) return [];
      reply = frame["result"];
    }
  } catch { return []; }
  if (reply?.["protocolVersion"] !== 1 || !object(reply["_meta"])) return [];
  const state = reply["_meta"]["modelState"];
  if (!object(state) || !Array.isArray(state["availableModels"])) return [];
  const models = new Map<string, ProviderModel>();
  for (const row of state["availableModels"]) {
    if (!object(row)) continue;
    const id = row["modelId"];
    if (typeof id !== "string" || ["default", "constructor", "prototype"].includes(id)
        || !/^[a-zA-Z0-9][a-zA-Z0-9._:-]*$/u.test(id)) continue;
    if (models.has(id)) return []; // Ambiguous effort metadata. Use the plain listing.
    const meta = row["_meta"];
    const efforts: ReasoningEffort[] = [];
    if (object(meta) && meta["supportsReasoningEffort"] === true && Array.isArray(meta["reasoningEfforts"])) {
      for (const choice of meta["reasoningEfforts"]) {
        if (!object(choice) || choice["value"] !== choice["id"]) continue;
        const effort = ReasoningEffortSchema.safeParse(choice["value"]);
        if (effort.success && !efforts.includes(effort.data)) efforts.push(effort.data);
      }
    }
    models.set(id, { id, efforts });
  }
  return [...models.values()];
}
