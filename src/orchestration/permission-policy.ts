import { CLAUDE_AUTO_ARGS, CLAUDE_READ_ONLY_UNSUPPORTED } from "../domain/permission-resolution.js";
import { z } from "zod";
import type { ApprovalMode, ProviderId, Sandbox } from "../domain/session.js";

export const ProviderPermissionPolicySchema = z.enum(["permissioned", "automatic"]);
export type ProviderPermissionPolicy = z.infer<typeof ProviderPermissionPolicySchema>;

/** Orchestrators need writable native modes; Claude Auto has no host read-only boundary. */
export function orchestratorSandbox(provider: ProviderId): Sandbox {
  return provider === "codex" || provider === "claude" ? "workspace-write" : "read-only";
}

export const CONFIGURABLE_PERMISSION_PROVIDERS = [
  "codex",
  "claude",
  "cursor",
  "antigravity",
  "grok",
] as const;

export type ConfigurablePermissionProvider =
  (typeof CONFIGURABLE_PERMISSION_PROVIDERS)[number];

export interface ProviderPermissionResolution {
  provider: ConfigurablePermissionProvider;
  policy: ProviderPermissionPolicy;
  nativeMode: string;
  launchArguments: readonly string[];
  application:
    | { kind: "approval-mode"; value: ApprovalMode }
    | { kind: "post-launch-command"; command: "/run-everything" };
}

export type ProviderPermissionResolutionResult =
  | { ok: true; value: ProviderPermissionResolution }
  | {
      ok: false;
      code: "PROVIDER_PERMISSION_POLICY_UNSUPPORTED";
      message: string;
    };

/**
 * Resolves one provider-neutral preference into explicit provider-native launch behavior.
 * Every supported mapping is named here; callers must surface failures rather than substituting.
 */
export function resolveProviderPermission(
  provider: ProviderId,
  policy: ProviderPermissionPolicy,
  sandbox: Sandbox,
): ProviderPermissionResolutionResult {
  if (provider === "codex") {
    const automatic = policy === "automatic";
    return {
      ok: true,
      value: {
        provider,
        policy,
        // Codex calls these "automatic" and "approve-for-me", but both mislead in the picker:
        // "approve-for-me" reads as "it approves for me" when it means "it asks me", and the
        // `-a never` beside it reads as "never allowed" rather than "never asks". Say the effect.
        nativeMode: automatic ? "never asks · sandboxed" : "asks you to approve",
        launchArguments: ["-a", automatic ? "never" : "on-request"],
        application: { kind: "approval-mode", value: automatic ? "auto" : "prompt" },
      },
    };
  }

  if (provider === "claude") {
    if (sandbox !== "workspace-write") {
      return { ok: false, code: "PROVIDER_PERMISSION_POLICY_UNSUPPORTED", message: CLAUDE_READ_ONLY_UNSUPPORTED };
    }
    return {
      ok: true,
      value: {
        provider,
        policy: "automatic",
        nativeMode: "auto mode",
        launchArguments: CLAUDE_AUTO_ARGS,
        application: { kind: "approval-mode", value: "auto" },
      },
    };
  }

  if (provider === "cursor") {
    if (policy === "automatic") {
      return {
        ok: true,
        value: {
          provider,
          policy,
          nativeMode: "/run-everything",
          launchArguments: [],
          application: { kind: "post-launch-command", command: "/run-everything" },
        },
      };
    }
    return {
      ok: true,
      value: {
        provider,
        policy,
        nativeMode: "normal",
        launchArguments: sandbox === "read-only" ? ["--mode", "plan"] : [],
        application: { kind: "approval-mode", value: "prompt" },
      },
    };
  }

  if ((provider === "grok" || provider === "antigravity") && policy === "permissioned") {
    return {
      ok: true,
      value: {
        provider,
        policy,
        nativeMode: "normal approvals",
        launchArguments: [],
        application: { kind: "approval-mode", value: "prompt" },
      },
    };
  }

  return {
    ok: false,
    code: "PROVIDER_PERMISSION_POLICY_UNSUPPORTED",
    message: provider === "grok" ? "Grok Build requires interactive approval" : provider === "antigravity"
      ? "Antigravity does not support automatic permission policy"
      : `Provider ${provider} has no permission policy mapping`,
  };
}

export function permissionProviderLabel(provider: ProviderId): string {
  if (provider === "grok") return "Grok Build";
  return provider === "cursor"
    ? "Composer"
    : provider === "antigravity"
      ? "Antigravity"
      : provider.length === 0
        ? provider
        : `${provider[0]!.toUpperCase()}${provider.slice(1)}`;
}
