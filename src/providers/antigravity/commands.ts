import type { JobRequest } from "../../domain/job.js";
import { isFableModel } from "../../domain/policy.js";
import type { ReasoningEffort, Sandbox } from "../../domain/session.js";
import { resolveProviderPermissionPlan } from "../../domain/permission-resolution.js";
import {
  buildProviderChildEnvironment,
  jobLaunchEnvironment,
} from "../launch-environment.js";
import { applyWorkerMode } from "../worker-mode.js";

type AntigravityInteractiveRequest = Pick<JobRequest, "provider" | "cwd" | "sandbox" | "model"> & {
  effort?: ReasoningEffort;
};

export interface AntigravityCommand {
  executable: "agy";
  args: string[];
  cwd: string;
  env: NodeJS.ProcessEnv;
  /** `agy` documents the one-shot prompt on argv, so stdin is closed empty. */
  stdin: "";
}

export interface AntigravityCommandOptions {
  /** Source-injectable so deterministic tests never depend on ambient process state. */
  sourceEnvironment?: Readonly<NodeJS.ProcessEnv>;
  /** Provider-documented interactive prompt mode; omitted for a promptless TUI launch. */
  initialPrompt?: string;
  /** Native Antigravity conversation UUID to reopen with `--conversation`. */
  conversationId?: string;
  /** Session-scoped customization directory carrying `.agents/{mcp_config,hooks,rules}`. */
  hostDirectory?: string;
  /** Session-only settings file passed via `--settings` (never persisted to operator config). */
  settingsPath?: string;
  /** Isolate this session in an embedded language server (`--no-server`). */
  isolatedServer?: boolean;
  /** Enable Antigravity Remote Control on start up (`--remote-control`, orchestrators only). */
  remoteControl?: boolean;
}

/**
 * Interactive command suitable for a broker-owned PTY.
 *
 * The session adapter consumes this builder after explicit provider registration. No continuation,
 * agent, or automatic model is added unless explicitly provided; an optional initial prompt uses
 * the documented interactive prompt flag.
 */
export function buildAntigravityInteractiveCommand(
  request: AntigravityInteractiveRequest,
  options: AntigravityCommandOptions = {},
): AntigravityCommand {
  assertAntigravityRequest(request);
  const args: string[] = [];
  if (options.conversationId !== undefined) {
    args.push("--conversation", options.conversationId);
  } else if (options.initialPrompt !== undefined) {
    args.push("--prompt-interactive", options.initialPrompt);
  }
  args.push(...antigravitySandboxArgs(request.sandbox));
  if (options.isolatedServer === true) args.push("--no-server");
  if (options.hostDirectory !== undefined) args.push("--add-dir", options.hostDirectory);
  if (options.settingsPath !== undefined) args.push("--settings", options.settingsPath);
  if (options.remoteControl === true) args.push("--remote-control");
  appendExplicitModel(args, request.model);
  appendExplicitEffort(args, request.effort);
  return command(request, args, options);
}

/**
 * One bounded `agy` invocation grounded in the committed B1 help evidence.
 *
 * `agy` advertises `--print`/`--prompt`, but no stdin input format and no structured output format.
 * The instruction is therefore the value of `--print`; stdout remains unstructured text.
 */
export function buildAntigravityHeadlessCommand(
  request: JobRequest,
  options: AntigravityCommandOptions = {},
): AntigravityCommand {
  assertAntigravityRequest(request);
  const args = [
    "--print",
    applyWorkerMode(request.instruction, request.workerMode),
    ...antigravitySandboxArgs(request.sandbox, true),
  ];
  appendExplicitModel(args, request.model);
  const built = command(request, args, options);
  return {
    ...built,
    env: jobLaunchEnvironment(
      options.sourceEnvironment ?? process.env,
      "antigravity",
      request,
    ),
  };
}

function command(
  request: Pick<JobRequest, "cwd">,
  args: string[],
  options: AntigravityCommandOptions,
): AntigravityCommand {
  return {
    executable: "agy",
    args,
    cwd: request.cwd,
    env: buildProviderChildEnvironment({
      source: options.sourceEnvironment ?? process.env,
      provider: "antigravity",
      cwd: request.cwd,
      terminal: "pty",
      identity: { role: "session" },
    }),
    stdin: "",
  };
}

/**
 * Antigravity's permission flags come from the shared resolver like every other provider's, so the
 * parity table and the argv cannot drift. Its two refusals keep their own error identities, because
 * callers already discriminate on them.
 */
function antigravitySandboxArgs(sandbox: Sandbox, antigravityHeadless = false): string[] {
  const plan = resolveProviderPermissionPlan("antigravity", { sandbox, antigravityHeadless });
  if (!plan.ok) {
    if (plan.code === "PROVIDER_SANDBOX_UNSUPPORTED") throw new AntigravityUnsupportedSandboxError();
    throw new AntigravityLaunchSafetyError(plan.message);
  }
  return [...plan.value.args];
}

function appendExplicitModel(args: string[], model: string | undefined): void {
  if (model !== undefined) args.push("--model", model);
}

function appendExplicitEffort(args: string[], effort: ReasoningEffort | undefined): void {
  if (effort === undefined) return;
  if (
    effort !== "low"
    && effort !== "medium"
    && effort !== "high"
    && effort !== "xhigh"
    && effort !== "max"
  ) {
    throw new AntigravityLaunchSafetyError(
      `unsupported effort ${effort}; agy supports low, medium, high, xhigh, or max`,
    );
  }
  args.push("--effort", effort);
}

function assertAntigravityRequest(
  request: Pick<JobRequest, "provider" | "model">,
): void {
  if (request.provider !== "antigravity") {
    throw new Error(`Antigravity adapter cannot run provider ${request.provider}`);
  }
  if (isFableModel(request.model)) {
    throw new AntigravityLaunchSafetyError("Fable models are never launched through Antigravity");
  }
  if (request.model?.startsWith("-") === true) {
    throw new AntigravityLaunchSafetyError(
      "an option-shaped model identifier is refused before argv construction",
    );
  }
}

export class AntigravityUnsupportedSandboxError extends Error {
  readonly code = "ANTIGRAVITY_WORKSPACE_WRITE_UNSUPPORTED";

  constructor() {
    super(
      "ANTIGRAVITY_WORKSPACE_WRITE_UNSUPPORTED: agy documents accept-edits, but committed " +
        "evidence does not establish that it preserves workspace-write without automatic approval",
    );
    this.name = "AntigravityUnsupportedSandboxError";
  }
}

export class AntigravityLaunchSafetyError extends Error {
  readonly code = "ANTIGRAVITY_LAUNCH_UNSAFE";

  constructor(reason: string) {
    super(`ANTIGRAVITY_LAUNCH_UNSAFE: ${reason}`);
    this.name = "AntigravityLaunchSafetyError";
  }
}
