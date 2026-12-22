export type AntigravityCapabilitySupport = "supported" | "unsupported" | "live-unverified";

export interface AntigravityCapability {
  readonly capability: string;
  readonly support: AntigravityCapabilitySupport;
  readonly reason: string;
}

/** Evidence register: adapter mechanics are distinct from live provider behavior. */
export const ANTIGRAVITY_CAPABILITIES: readonly AntigravityCapability[] = [
  {
    capability: "interactive-command",
    support: "supported",
    reason: "Antigravity 1.6.1 ran a worker and a follow-up through an isolated broker on 2026-12-22.",
  },
  {
    capability: "headless-one-shot-mechanics",
    support: "supported",
    reason: "fixture-proven bounded process mechanics for the help-advertised --print form",
  },
  {
    capability: "structured-streaming",
    support: "unsupported",
    reason: "agy offers --output-format stream-json. This one-shot adapter consumes plain text and does not advertise streamed results.",
  },
  {
    capability: "read-only",
    support: "supported",
    reason: "Antigravity 1.6.1 reported the requested fixture edit was unavailable on 2026-12-22. The file stayed unchanged during both 501 turns. Session rules deny edits and commands.",
  },
  {
    capability: "workspace-write",
    support: "supported",
    reason:
      "Antigravity 1.6.1 prompted before a workspace edit on 2026-12-22. Approval saved the reviewed diff and denial left the file unchanged. Headless edits are unsupported.",
  },
  {
    capability: "agent-selection-from-contract",
    support: "unsupported",
    reason: "the shared request has no explicit agent field and opaque role is never reinterpreted",
  },
  {
    capability: "automatic-model-or-agent-selection",
    support: "unsupported",
    reason: "Cyberdeck neither chooses nor infers a provider-native model or agent",
  },
  {
    capability: "routing-fallback-retry",
    support: "unsupported",
    reason: "the adapter runs only the explicitly selected provider once",
  },
  {
    capability: "durable-headless-conversation",
    support: "unsupported",
    reason: "each bounded job is a fresh invocation and emits no continuation flag",
  },
  {
    capability: "usage-reporting",
    support: "unsupported",
    reason: "Plain-text turns carry no reliable usage envelope. Missing usage remains absent.",
  },
  {
    capability: "conversation-resume",
    support: "supported",
    reason: "Antigravity 1.6.1 recalled a synthetic answer after --conversation resume on 2026-12-22. Resume requires a bound native ID.",
  },
  {
    capability: "mcp-hosting",
    support: "supported",
    reason: "Antigravity 1.6.1 used scoped reply and progress tools on 2026-12-22. Each launch has isolated MCP settings. Tools may need a follow-up turn.",
  },
  {
    capability: "orchestrator-remote-control",
    support: "supported",
    reason: "orchestrator launches pass --remote-control for phone/web session handoff without blocking the TUI",
  },
  {
    capability: "plain-text-result-interpretation",
    support: "live-unverified",
    reason: "Plain-text output requires a separate result interpreter. A successful process exit does not prove task completion.",
  },
  {
    capability: "headless-prompt-and-output-runtime",
    support: "live-unverified",
    reason: "Qualify the installed CLI with an authorized model call before relying on its print-mode output.",
  },
  {
    capability: "authentication-status",
    support: "live-unverified",
    reason: "agy help documents no authentication-status command",
  },
];

export function antigravityCapability(name: string): AntigravityCapability | undefined {
  return ANTIGRAVITY_CAPABILITIES.find((capability) => capability.capability === name);
}
