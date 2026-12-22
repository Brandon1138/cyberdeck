import { realpath, rm } from "node:fs/promises";
import { join } from "node:path";
import type { SessionRecord } from "../../domain/session.js";
import { ANTIGRAVITY_READ_ONLY_SETTINGS, ANTIGRAVITY_REVIEW_SETTINGS } from "../../domain/permission-resolution.js";
import type { CyberdeckMcpLaunch } from "../provider.js";
import { hasReplyPort, relayServer, REPLY_SERVER, REPLY_TOOL } from "../relay-reply.js";
import { noticeHookCommandLine, NOTICE_HOOK_TIMEOUT_SECONDS } from "../notice-hook-command.js";
import { shellQuote } from "../shell-quote.js";
import {
  sessionLaunchFilePath,
  writeSessionLaunchFile,
  type SessionLaunchFilesOptions,
} from "../session-launch-files.js";

/**
 * Host the Cyberdeck MCP server, orchestrator instructions, and lifecycle hooks inside one
 * Antigravity session without mutating `~/.gemini/config/mcp_config.json`, the operator's
 * workspace repository, or `HOME`.
 *
 * Verified against `agy 1.6.0`:
 * - `--add-dir <hostDirectory>` causes `agy` to scan `<hostDirectory>/.agents/` for
 *   `mcp_config.json`, `hooks.json`, and `rules/AGENTS.md` without touching `session.cwd`.
 * - A server keyed `"cyberdeck"` in `.agents/mcp_config.json` registers with exact server name
 *   `cyberdeck` (unlike a plugin-bundled server, which prefixes `<plugin>_<server>`).
 * - `--settings <settingsPath>` applies session-only settings that are never persisted to
 *   `~/.gemini/antigravity-cli/settings.json`: pre-approving `mcp(cyberdeck/*)` without widening
 *   shell or file permissions, and trusting the session's `cwd` and private `hostDirectory` so
 *   multi-folder Restricted Mode does not block `.agents/mcp_config.json` or `.agents/hooks.json`.
 * - `--no-server` isolates the embedded language server so concurrent Antigravity sessions with
 *   distinct `--actor-session` MCP bridges never share one server instance.
 */
const MCP_HOST_ROOT = "antigravity-mcp";
const MCP_SERVER_KEY = "cyberdeck";
const SESSION_START_HOOK_TIMEOUT_SECONDS = 5;

export const ANTIGRAVITY_CYBERDECK_MCP_PERMISSION = `mcp(${MCP_SERVER_KEY}/*)`;

export interface AntigravityMcpHostPaths {
  /** Passed via `--add-dir`; contains `.agents/{mcp_config.json, hooks.json, rules/AGENTS.md}`. */
  hostDirectory: string;
  /** Passed via `--settings`; session-only permissions and trust for this launch. */
  settingsPath: string;
}

export interface AntigravityMcpHostOptions extends SessionLaunchFilesOptions {
  canonicalize?: (path: string) => Promise<string>;
}

export function antigravityMcpHostPaths(
  sessionId: string,
  options: SessionLaunchFilesOptions = {},
): AntigravityMcpHostPaths {
  return {
    hostDirectory: sessionLaunchFilePath(sessionId, join(MCP_HOST_ROOT, "host"), options),
    settingsPath: sessionLaunchFilePath(sessionId, join(MCP_HOST_ROOT, "settings.json"), options),
  };
}

/**
 * Write the session-scoped `.agents/mcp_config.json`, optional `.agents/rules/AGENTS.md`, and
 * session-only `settings.json`. Every write is a full overwrite so launch and resume are idempotent.
 */
export async function writeAntigravityMcpHost(
  session: SessionRecord,
  mcp: CyberdeckMcpLaunch,
  options: AntigravityMcpHostOptions = {},
): Promise<void> {
  const reply = session.sandbox === "read-only" && hasReplyPort(session.cwd);
  const allow = [
    ...(session.kind ? [ANTIGRAVITY_CYBERDECK_MCP_PERMISSION] : []),
    ...(reply ? [`mcp(${REPLY_SERVER}/${REPLY_TOOL})`] : []),
  ];
  const hostRoot = join(MCP_HOST_ROOT, "host");
  const agentsRoot = join(hostRoot, ".agents");
  const rulesPath = join(agentsRoot, "rules", "AGENTS.md");
  await Promise.all([
    writeSessionLaunchFile(
      session.id,
      join(agentsRoot, "mcp_config.json"),
      `${JSON.stringify({
        mcpServers: {
          ...(session.kind ? { [MCP_SERVER_KEY]: {
            command: mcp.nodePath, args: [mcp.cliPath, "mcp", "--actor-session", session.id],
          } } : {}),
          ...(reply ? { [REPLY_SERVER]: relayServer(session.cwd, mcp) } : {}),
        },
      }, null, 2)}\n`,
      options,
    ),
    session.providerInstructions !== undefined
      ? writeSessionLaunchFile(
          session.id,
          rulesPath,
          `${session.providerInstructions}\n`,
          options,
        )
      : rm(sessionLaunchFilePath(session.id, rulesPath, options), { force: true }),
  ]);

  const hostDir = sessionLaunchFilePath(session.id, hostRoot, options);
  const canonicalize = options.canonicalize ?? bestEffortRealpath;
  const [canonicalCwd, canonicalHost] = await Promise.all([
    canonicalize(session.cwd),
    canonicalize(hostDir),
  ]);
  const trustedWorkspaces = canonicalCwd === canonicalHost
    ? [canonicalCwd]
    : [canonicalCwd, canonicalHost];

  await writeSessionLaunchFile(
    session.id,
    join(MCP_HOST_ROOT, "settings.json"),
    `${JSON.stringify({
      trustedWorkspaces,
      ...(session.sandbox === "workspace-write" ? ANTIGRAVITY_REVIEW_SETTINGS : {
        ...ANTIGRAVITY_READ_ONLY_SETTINGS,
        permissions: { ...ANTIGRAVITY_READ_ONLY_SETTINGS.permissions, allow },
      }),
    }, null, 2)}\n`,
    options,
  );
}

/**
 * Rewrite Antigravity lifecycle hooks on every launch/resume.
 *
 * All managed sessions (`orchestrator` and `worker`) install a lightweight `SessionStart` +
 * `PreInvocation` hook so Cyberdeck captures Antigravity's native `conversationId` and
 * `transcriptPath` for resume and observed-model reads. Only orchestrators inject pending inbox
 * notices; workers pass `--bind-only` so orchestrator notices never reach a worker.
 */
export async function writeAntigravityHooks(
  session: SessionRecord,
  mcp: CyberdeckMcpLaunch | undefined,
  stateDirectory: string | undefined,
  options: SessionLaunchFilesOptions = {},
): Promise<void> {
  const hooksRelPath = join(MCP_HOST_ROOT, "host", ".agents", "hooks.json");
  const reply = mcp && session.sandbox === "read-only" && hasReplyPort(session.cwd)
    ? relayServer(session.cwd, mcp) : undefined;
  if ((session.kind === undefined && !reply) || mcp === undefined || stateDirectory === undefined) {
    await rm(sessionLaunchFilePath(session.id, hooksRelPath, options), { force: true });
    return;
  }
  const orchestrator = session.kind === "orchestrator";
  const command = (event: string, bindOnly: boolean) => noticeHookCommandLine({
    nodePath: mcp.nodePath,
    cliPath: mcp.cliPath,
    sessionId: session.id,
    stateDirectory,
    format: "antigravity",
    event,
    bindOnly,
  });
  // Only PreInvocation can inject a notice. Stop is a silent, generation-bound receipt.
  const stop = [command("Stop", true)];
  if (orchestrator) {
    stop.push("--generation", String(session.generation ?? 1));
    if ((session.generation ?? 1) === 1 && session.initialInstructionId) {
      stop.push("--initial-instruction-id", shellQuote(session.initialInstructionId));
    }
  }
  await writeSessionLaunchFile(
    session.id,
    hooksRelPath,
    `${JSON.stringify({
      ...(reply ? { fleet_reply: { Stop: [{
        type: "command", timeout: 30,
        command: [reply.command, ...reply.args, "--agy-stop"].map(shellQuote).join(" "),
      }] } } : {}),
      ...(session.kind ? { cyberdeck: {
        SessionStart: [{
          type: "command",
          command: command("SessionStart", true),
          timeout: SESSION_START_HOOK_TIMEOUT_SECONDS,
        }],
        Stop: [{ type: "command", timeout: 10, command: stop.join(" ") }],
        PreInvocation: [{
          type: "command",
          command: command("PreInvocation", !orchestrator),
          timeout: NOTICE_HOOK_TIMEOUT_SECONDS,
        }],
      } } : {}),
    }, null, 2)}\n`,
    options,
  );
}

async function bestEffortRealpath(path: string): Promise<string> {
  return realpath(path).catch(() => path);
}
