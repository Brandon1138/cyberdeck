import type { ApprovalMode, ProviderId, Sandbox } from "./session.js";

/**
 * What a stored permission request actually means, independent of any provider's vocabulary.
 *
 * The two dimensions are deliberately separate because the providers conflate them in opposite
 * directions. Codex names the write boundary (`-s`) and the prompt boundary (`-a`) with two flags
 * and applies both literally. Claude has one flag for both, so `--permission-mode auto` answers the
 * prompt question by widening the write question — which is exactly how the same stored request
 * became `-s read-only -a never` for a Codex worker and an unrestricted Claude worker.
 */
export interface EffectivePermission {
  /** Whether the session may modify files at all. */
  writes: "denied" | "workspace";
  /** Whether the session stops for a human approval before acting. */
  prompts: "interactive" | "never";
}

/**
 * The one place a `(sandbox, approvalMode)` pair becomes meaning. `approvalMode` is optional on the
 * wire and absent means `prompt`, which is why an unconfigured provider preference lands a worker
 * at an approval prompt rather than at automatic execution.
 */
export function resolveEffectivePermission(
  sandbox: Sandbox,
  approvalMode: ApprovalMode = "prompt",
): EffectivePermission {
  return {
    writes: sandbox === "workspace-write" ? "workspace" : "denied",
    prompts: approvalMode === "auto" ? "never" : "interactive",
  };
}

export function describeEffectivePermission(permission: EffectivePermission): string {
  const writes = permission.writes === "workspace" ? "may write its workspace" : "cannot write";
  const prompts = permission.prompts === "never" ? "never asks" : "asks before acting";
  return `${writes}, ${prompts}`;
}

/**
 * A requested capability the provider cannot deliver. Never silent: every shortfall is carried out
 * of resolution so worker start can refuse or warn with the provider's own reason.
 */
export interface PermissionShortfall {
  code: "APPROVAL_PROMPTS_REMAIN" | "MCP_APPROVAL_PROMPTS_REMAIN";
  message: string;
}

export type ProviderPostLaunchStep = "cursor-run-everything";

export interface ProviderPermissionPlan {
  provider: ProviderId;
  /** What the stored request asked for. */
  requested: EffectivePermission;
  /**
   * What the emitted flags actually deliver. `writes` always equals `requested.writes` — a provider
   * that cannot match the requested write boundary refuses instead of diverging. `prompts` may fall
   * back to `interactive`, and only ever in that direction, always with a matching shortfall.
   */
  achieved: EffectivePermission;
  /** Provider-native permission flags, in emission order. Contains nothing else. */
  args: readonly string[];
  /** Steps the adapter must run after launch for `achieved` to hold. */
  postLaunch: readonly ProviderPostLaunchStep[];
  shortfalls: readonly PermissionShortfall[];
}

export type PermissionResolutionFailureCode =
  | "PROVIDER_SANDBOX_UNSUPPORTED"
  | "PROVIDER_APPROVAL_MODE_UNSUPPORTED"
  | "WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE";

export type ProviderPermissionPlanResult =
  | { ok: true; value: ProviderPermissionPlan }
  | { ok: false; code: PermissionResolutionFailureCode; message: string };

export interface ProviderPermissionRequest {
  sandbox: Sandbox;
  approvalMode?: ApprovalMode | undefined;
  /**
   * Use Codex's automatic approval reviewer rather than the legacy `-a never` spelling. The
   * reviewer is deliberately opt-in because `--approve-for-me` also selects workspace-write; only
   * top-level Codex orchestrators request that combined preset. Workers keep the exact independent
   * sandbox and prompt dimensions recorded on their session.
   */
  codexApproveForMe?: boolean | undefined;
  /**
   * Absolute directories that must be writable alongside the workspace root. This is the mechanism
   * a worker needs to run `git worktree add`: the repository's git common directory lives outside
   * the worktree it is creating, and every provider blocks writes there without an explicit grant.
   */
  writableRoots?: readonly string[] | undefined;
  /** Whether the Cyberdeck MCP server is injected into this session. */
  mcpInjected?: boolean | undefined;
  /** Cursor's read-only mode differs between an interactive worker (`plan`) and a Scout (`ask`). */
  cursorReadOnlyMode?: "plan" | "ask" | undefined;
  /** One-shot agy jobs stay in Plan. Interactive Auto still permits provider prompts. */
  antigravityHeadless?: boolean | undefined;
}

/** Claude's `--permission-mode` values Cyberdeck is willing to emit. `bypassPermissions` and
 * `dontAsk` are not among them and never will be. */
export const CLAUDE_PERMISSION_MODES = {
  "read-only": "plan",
  "workspace-write": { interactive: "manual", never: "auto" },
} as const;

const MCP_APPROVAL_AUTOMATIC: Record<ProviderId, boolean> = {
  // Worker launches still use the independent `-a never` flag, which does not provide automatic
  // review for MCP approval requests. Codex orchestrators opt into `--approve-for-me` below; that
  // combined preset is detected from the resolved plan rather than widening every Codex worker.
  codex: false,
  // `--permission-mode auto` covers tool use, MCP tools included.
  claude: true,
  // The session-scoped `cli-config.json` allows exactly `Mcp(plugin-cyberdeck-cyberdeck:*)`, so MCP
  // approval is granted at launch rather than by the approval mode.
  cursor: true,
  grok: false,
  // The session-scoped `--settings` file allows exactly `mcp(cyberdeck/*)`, so MCP approval is
  // granted at launch without widening shell or file permissions.
  antigravity: true,
};

function addDirArgs(roots: readonly string[]): string[] {
  return roots.flatMap((root) => ["--add-dir", root]);
}

// command(*) covers shell commands both inside and outside the sandbox.
// AGY rejects the separate unsandboxed rule on non-enterprise accounts.
export const ANTIGRAVITY_READ_ONLY_SETTINGS = {
  allowNonWorkspaceAccess: false,
  enableTerminalSandbox: true,
  permissions: { allow: [], deny: ["write_file(*)", "command(*)"] },
} as const;

// Native Auto selects the interactive workflow. Explicit Ask rules take precedence
// over Auto's write and terminal defaults. Never translate this into a grant to
// approve a Cyberdeck action on the operator's behalf.
export const ANTIGRAVITY_REVIEW_SETTINGS = {
  toolPermission: "strict",
  permissions: { allow: [], ask: ["write_file(*)", "command(*)"] },
  allowNonWorkspaceAccess: false,
  enableTerminalSandbox: true,
} as const;

/**
 * Resolves one stored permission request into exactly one provider's launch behavior.
 *
 * This is the only place a sandbox or an approval mode becomes provider-native, so the
 * adapters cannot drift into meaning different things by the same request. Callers must surface a
 * failure rather than substituting a nearby mode, and must surface `shortfalls` rather than letting
 * a worker discover them at a prompt nobody is watching.
 */
export function resolveProviderPermissionPlan(
  provider: ProviderId,
  request: ProviderPermissionRequest,
): ProviderPermissionPlanResult {
  const requested = resolveEffectivePermission(request.sandbox, request.approvalMode);
  const writableRoots = request.writableRoots ?? [];

  if (writableRoots.length > 0 && requested.writes === "denied") {
    return {
      ok: false,
      code: "WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE",
      message:
        `Writable roots were requested for a read-only ${provider} session: `
        + `${writableRoots.join(", ")}. A read-only sandbox cannot grant them; ask for `
        + "sandbox workspace-write, or drop the roots.",
    };
  }

  if (provider === "grok") {
    if (writableRoots.length > 0) {
      return { ok: false, code: "PROVIDER_SANDBOX_UNSUPPORTED", message: "Grok Build supports a single workspace." };
    }
    if (requested.prompts === "never") {
      return { ok: false, code: "PROVIDER_APPROVAL_MODE_UNSUPPORTED", message: "Grok Build requires interactive approval." };
    }
    return {
      ok: true,
      value: {
        provider, requested, achieved: requested,
        args: ["--sandbox", requested.writes === "workspace" ? "workspace" : "read-only", "--permission-mode", "default"],
        postLaunch: [], shortfalls: [],
      },
    };
  }

  if (provider === "antigravity") {
    if (requested.writes === "workspace" && (request.antigravityHeadless || writableRoots.length > 0)) {
      return {
        ok: false,
        code: "PROVIDER_SANDBOX_UNSUPPORTED",
        message: "Antigravity workspace-write requires an interactive worker with a single workspace.",
      };
    }
    if (requested.prompts === "never") {
      return {
        ok: false,
        code: "PROVIDER_APPROVAL_MODE_UNSUPPORTED",
        message: "antigravity does not support Cyberdeck approval mode auto",
      };
    }
    return {
      ok: true,
      value: {
        provider,
        requested,
        achieved: requested,
        args: [
          "--mode", request.antigravityHeadless ? "plan" : "auto", "--sandbox", "--no-server", "--settings",
          JSON.stringify(requested.writes === "workspace" ? ANTIGRAVITY_REVIEW_SETTINGS : ANTIGRAVITY_READ_ONLY_SETTINGS),
        ],
        postLaunch: [],
        shortfalls: [],
      },
    };
  }

  const plan = provider === "codex"
    ? codexPlan(requested, writableRoots, request.codexApproveForMe === true)
    : provider === "claude"
      ? claudePlan(requested, writableRoots)
      : cursorPlan(requested, writableRoots, request.cursorReadOnlyMode ?? "plan");

  const shortfalls = [...plan.shortfalls];
  const codexAutomaticReviewer = provider === "codex" && plan.args.includes("--approve-for-me");
  if (
    request.mcpInjected === true
    && requested.prompts === "never"
    && !codexAutomaticReviewer
    && !MCP_APPROVAL_AUTOMATIC[provider]
  ) {
    shortfalls.push({
      code: "MCP_APPROVAL_PROMPTS_REMAIN",
      message:
        `${provider} applies automatic approval to shell execution but not to Cyberdeck MCP tool `
        + "calls, so a session that reports over MCP will still stop at an interactive approval "
        + "prompt. Instruct it to report through the `cyberdeck` CLI instead.",
    });
  }
  return { ok: true, value: { ...plan, shortfalls } };
}

function codexPlan(
  requested: EffectivePermission,
  writableRoots: readonly string[],
  approveForMe: boolean,
): ProviderPermissionPlan {
  if (approveForMe) {
    if (requested.writes !== "workspace" || requested.prompts !== "never") {
      return {
        provider: "codex",
        requested,
        achieved: requested,
        args: [
          "-s",
          requested.writes === "workspace" ? "workspace-write" : "read-only",
          "-a",
          requested.prompts === "never" ? "never" : "on-request",
          ...addDirArgs(writableRoots),
        ],
        postLaunch: [],
        shortfalls: [],
      };
    }
    return {
      provider: "codex",
      requested,
      achieved: requested,
      args: ["--approve-for-me", ...addDirArgs(writableRoots)],
      postLaunch: [],
      shortfalls: [],
    };
  }
  // Outside the reviewed orchestrator preset, Codex names both dimensions natively and applies
  // both literally, so these flags are a direct transcription of the request.
  return {
    provider: "codex",
    requested,
    achieved: requested,
    args: [
      "-s",
      requested.writes === "workspace" ? "workspace-write" : "read-only",
      "-a",
      requested.prompts === "never" ? "never" : "on-request",
      ...addDirArgs(writableRoots),
    ],
    postLaunch: [],
    shortfalls: [],
  };
}

function claudePlan(
  requested: EffectivePermission,
  writableRoots: readonly string[],
): ProviderPermissionPlan {
  if (requested.writes === "denied") {
    // `plan` is Claude's only mode that denies writes. It is therefore what a read-only request
    // resolves to whatever the approval mode says: `auto` would answer the approval question by
    // granting writes the request explicitly refused.
    return {
      provider: "claude",
      requested,
      achieved: { writes: "denied", prompts: "interactive" },
      args: ["--permission-mode", CLAUDE_PERMISSION_MODES["read-only"]],
      postLaunch: [],
      shortfalls: requested.prompts === "never"
        ? [{
            code: "APPROVAL_PROMPTS_REMAIN",
            message:
              "Claude's only write-denying permission mode is `plan`, which still asks before "
              + "leaving it. Automatic approval cannot be honored without widening the read-only "
              + "sandbox this request asked for.",
          }]
        : [],
    };
  }
  return {
    provider: "claude",
    requested,
    achieved: requested,
    args: [
      "--permission-mode",
      CLAUDE_PERMISSION_MODES["workspace-write"][requested.prompts],
      ...addDirArgs(writableRoots),
    ],
    postLaunch: [],
    shortfalls: [],
  };
}

function cursorPlan(
  requested: EffectivePermission,
  writableRoots: readonly string[],
  readOnlyMode: "plan" | "ask",
): ProviderPermissionPlan {
  if (requested.writes === "denied") {
    // `/run-everything` is not scoped to the write boundary, so running it inside a read-only
    // session would silently widen the request the same way Claude's `auto` did. It is withheld and
    // the remaining prompts are declared instead.
    return {
      provider: "cursor",
      requested,
      achieved: { writes: "denied", prompts: "interactive" },
      args: ["--sandbox", "enabled", "--mode", readOnlyMode],
      postLaunch: [],
      shortfalls: requested.prompts === "never"
        ? [{
            code: "APPROVAL_PROMPTS_REMAIN",
            message:
              "Cursor grants automatic approval with `/run-everything`, which is not bounded by the "
              + "read-only mode. It is withheld so a read-only request is not widened; the session "
              + "keeps asking.",
          }]
        : [],
    };
  }
  // Cursor advertises only plan and ask as read-only modes, so workspace-write omits `--mode` and
  // relies on the normal agent mode with the sandbox still explicit.
  return {
    provider: "cursor",
    requested,
    achieved: requested,
    args: ["--sandbox", "enabled", ...addDirArgs(writableRoots)],
    postLaunch: requested.prompts === "never" ? ["cursor-run-everything"] : [],
    shortfalls: [],
  };
}
