import type { ApprovalMode, Sandbox } from "../../domain/session.js";
import { resolveProviderPermissionPlan } from "../../domain/permission-resolution.js";

/** Headless jobs have no independent read-only workspace mount. */
export function claudePermissionMode(
  sandbox: Sandbox,
  approvalMode: ApprovalMode = "prompt",
): string {
  return claudePermissionArgs(sandbox, approvalMode)[1]!;
}

/** Every Claude permission flag for one request, including writable-root grants. */
export function claudePermissionArgs(
  sandbox: Sandbox,
  approvalMode: ApprovalMode = "prompt",
  writableRoots: readonly string[] = [],
  claudeReadOnlyMount = false,
): string[] {
  const plan = resolveProviderPermissionPlan("claude", { sandbox, approvalMode, writableRoots, claudeReadOnlyMount });
  if (!plan.ok) throw Object.assign(new Error(plan.message), { code: plan.code });
  return [...plan.value.args];
}
