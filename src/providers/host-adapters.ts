import type { CyberdeckMcpLaunch } from "./provider.js";
import { AntigravityProviderAdapter } from "./antigravity/session-adapter.js";
import { CursorProviderAdapter } from "./cursor/session-adapter.js";
import { GrokProviderAdapter } from "./grok/session-adapter.js";

/** These providers share the broker-owned MCP launch and state root. */
export function hostAdapters(mcp: CyberdeckMcpLaunch, stateDirectory: string) {
  return {
    grok: new GrokProviderAdapter({ mcp, stateDirectory }),
    cursor: new CursorProviderAdapter({ mcp, stateDirectory }),
    antigravity: new AntigravityProviderAdapter({ mcp, stateDirectory }),
  };
}
