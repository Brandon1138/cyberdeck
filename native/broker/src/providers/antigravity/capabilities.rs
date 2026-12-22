#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Capability {
    pub capability: &'static str,
    pub support: &'static str,
    pub reason: &'static str,
}
pub fn antigravity_capability(name: &str) -> Option<&'static Capability> {
    ANTIGRAVITY_CAPABILITIES
        .iter()
        .find(|c| c.capability == name)
}
pub const ANTIGRAVITY_CAPABILITIES: &[Capability] = &[
    Capability {
        capability: "interactive-command",
        support: "supported",
        reason: "Antigravity 1.6.1 ran a worker and a follow-up through an isolated broker on 2026-12-22.",
    },
    Capability {
        capability: "headless-one-shot-mechanics",
        support: "supported",
        reason: "fixture-proven bounded process mechanics for the help-advertised --print form",
    },
    Capability {
        capability: "structured-streaming",
        support: "unsupported",
        reason: "agy offers --output-format stream-json. This one-shot adapter consumes plain text and does not advertise streamed results.",
    },
    Capability {
        capability: "read-only",
        support: "supported",
        reason: "Antigravity 1.6.1 reported the requested fixture edit was unavailable on 2026-12-22. The file stayed unchanged during both 501 turns. Session rules deny edits and commands.",
    },
    Capability {
        capability: "workspace-write",
        support: "supported",
        reason: "Antigravity 1.6.1 prompted before a workspace edit on 2026-12-22. Approval saved the reviewed diff and denial left the file unchanged. Headless edits are unsupported.",
    },
    Capability {
        capability: "agent-selection-from-contract",
        support: "unsupported",
        reason: "the shared request has no explicit agent field and opaque role is never reinterpreted",
    },
    Capability {
        capability: "automatic-model-or-agent-selection",
        support: "unsupported",
        reason: "Cyberdeck neither chooses nor infers a provider-native model or agent",
    },
    Capability {
        capability: "routing-fallback-retry",
        support: "unsupported",
        reason: "the adapter runs only the explicitly selected provider once",
    },
    Capability {
        capability: "durable-headless-conversation",
        support: "unsupported",
        reason: "each bounded job is a fresh invocation and emits no continuation flag",
    },
    Capability {
        capability: "usage-reporting",
        support: "unsupported",
        reason: "Plain-text turns carry no reliable usage envelope. Missing usage remains absent.",
    },
    Capability {
        capability: "conversation-resume",
        support: "supported",
        reason: "Antigravity 1.6.1 recalled a synthetic answer after --conversation resume on 2026-12-22. Resume requires a bound native ID.",
    },
    Capability {
        capability: "mcp-hosting",
        support: "supported",
        reason: "Antigravity 1.6.1 used scoped reply and progress tools on 2026-12-22. Each launch has isolated MCP settings. Tools may need a follow-up turn.",
    },
    Capability {
        capability: "orchestrator-remote-control",
        support: "supported",
        reason: "orchestrator launches pass --remote-control for phone/web session handoff without blocking the TUI",
    },
    Capability {
        capability: "plain-text-result-interpretation",
        support: "live-unverified",
        reason: "Plain-text output requires a separate result interpreter. A successful process exit does not prove task completion.",
    },
    Capability {
        capability: "headless-prompt-and-output-runtime",
        support: "live-unverified",
        reason: "Qualify the installed CLI with an authorized model call before relying on its print-mode output.",
    },
    Capability {
        capability: "authentication-status",
        support: "live-unverified",
        reason: "agy help documents no authentication-status command",
    },
];
