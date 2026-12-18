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
        reason: "fixture-proven command construction for a broker-owned PTY; live launch is unverified",
    },
    Capability {
        capability: "headless-one-shot-mechanics",
        support: "supported",
        reason: "fixture-proven bounded process mechanics for the help-advertised --print form",
    },
    Capability {
        capability: "structured-streaming",
        support: "unsupported",
        reason: "agy documents no output-format or structured-streaming surface",
    },
    Capability {
        capability: "workspace-write",
        support: "unsupported",
        reason: "accept-edits is documented, but committed evidence does not prove equivalence to workspace-write without automatic approval",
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
        reason: "no documented usage envelope exists; missing usage remains absent",
    },
    Capability {
        capability: "conversation-resume",
        support: "supported",
        reason: "reopens the bound native conversation via --conversation once captured by hook metadata; fails closed when unbound",
    },
    Capability {
        capability: "mcp-hosting",
        support: "supported",
        reason: "session-scoped --add-dir .agents/mcp_config.json and --settings mcp(cyberdeck/*) allowlist with --no-server isolation",
    },
    Capability {
        capability: "orchestrator-remote-control",
        support: "supported",
        reason: "orchestrator launches pass --remote-control for phone/web session handoff without blocking the TUI",
    },
    Capability {
        capability: "plain-text-result-interpretation",
        support: "live-unverified",
        reason: "agy documents neither a result envelope nor exit-code semantics",
    },
    Capability {
        capability: "headless-prompt-and-output-runtime",
        support: "live-unverified",
        reason: "verifying prompt arity and actual print output requires a forbidden model call",
    },
    Capability {
        capability: "authentication-status",
        support: "live-unverified",
        reason: "agy help documents no authentication-status command",
    },
];
