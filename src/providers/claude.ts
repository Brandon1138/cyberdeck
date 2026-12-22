import type { SessionRecord } from "../domain/session.js";
import { evaluateClaudeLaunchSafety } from "../domain/policy.js";
import { ClaudeLaunchSafetyError } from "./claude/headless-command.js";
import { verifyClaudeAuto } from "./claude/verify-auto.js";
import type { ProviderSessionTerminal } from "../orchestration/session/provider-ports.js";
import { claudePermissionArgs } from "./claude/permissions.js";
import type { CyberdeckMcpLaunch, ProviderAdapter, ProviderLaunchSpec } from "./provider.js";
import { sessionLaunchEnvironment } from "./launch-environment.js";
import { workspaceWritableRoots } from "../domain/worker-workspace.js";
import {
  resolveAllowlistedMcpServers,
  type McpAllowlistPaths,
} from "./claude/mcp-allowlist.js";
import {
  removeSessionLaunchFiles,
  sessionLaunchFilePath,
  writeSessionLaunchFile,
  type SessionLaunchFilesOptions,
} from "./session-launch-files.js";
import { UnsupportedProviderEffortError } from "./session-adapter-errors.js";
import {
  addClaudeNoSubagentArgs,
  CLAUDE_ORCHESTRATOR_TOOL_DENIALS,
  CLAUDE_NO_SUBAGENT_ENV,
} from "./claude/no-subagents.js";
import { claudeLaunchSettings } from "./claude/launch-settings.js";
import {
  claudeUserSettingsPath,
  readClaudeOperatorVoice,
  type ClaudeOperatorVoice,
} from "./claude/operator-voice.js";
import type { ClaudeTranscriptHookCommand } from "./claude/transcript-hook.js";

/**
 * One `--settings` file per session: transcript hook and, for orchestrators, the endpoint pin and
 * the operator's voice keys.
 */
const LAUNCH_SETTINGS_FILE = "launch-settings.json";

export interface ClaudeProviderAdapterOptions extends SessionLaunchFilesOptions {
  mcp?: CyberdeckMcpLaunch;
  /** Only the guest adapter can rely on OrbStack inspecting the bind mount before spawn. */
  guestWorkspaceMount?: boolean;
  sourceEnvironment?: Readonly<NodeJS.ProcessEnv>;
  /** Overrides the operator state `resolveAllowlistedMcpServers` reads; for tests. */
  mcpAllowlist?: McpAllowlistPaths;
  /** Overrides the user settings file an orchestrator's voice keys are copied from; for tests. */
  operatorSettingsPath?: string;
  /** Where the transcript-rebind hook writes its binding. Omitted, no hook is installed. */
  stateDirectory?: string;
  /** Explicit execution-owned native conversation for resume after clear/compact. */
  nativeSessionId?: string;
  /**
   * Pre-spawn workspace trust for the session cwd. The broker supplies a policy-gated hook — trust
   * is written only for repositories the operator granted (`cyberdeck modal-answers on`), so the
   * adapter never decides trust on its own. Omitted, the folder-trust dialog surfaces as before.
   */
  workspaceTrust?: (cwd: string) => Promise<void>;
}

/**
 * Claude's durable interactive (PTY) launch. The bounded/headless path lives in
 * `./claude/dispatch-adapter.js`; interactive versus headless is an execution dimension of one
 * provider, not two providers.
 */
const CLAUDE_SUBMIT_KEY = "\u001b[13u";

export class ClaudeProviderAdapter implements ProviderAdapter {
  readonly id = "claude" as const;

  constructor(private readonly options: ClaudeProviderAdapterOptions = {}) {}

  validateSandbox(session: Pick<SessionRecord, "sandbox">): void {
    claudePermissionArgs(session.sandbox);
  }

  readonly verifyLaunch = verifyClaudeAuto;

  deferInitialPrompt(): boolean { return true; }

  async submitInputToTerminal(message: string, terminal: ProviderSessionTerminal): Promise<void> {
    if (message.includes("\u001b")) {
      throw Object.assign(new Error("Claude initial prompt contains terminal escapes"), { code: "INVALID_REQUEST" });
    }
    await this.verifyLaunch(terminal);
    terminal.write(this.submitInput('\u001b[200~' + message + '\u001b[201~'));
  }

  submitInput(message: string): Buffer {
    // Claude enables Kitty keyboard disambiguation in its PTY (`CSI > 1 u`). A legacy carriage
    // return is then only text-editing input; synthesize the negotiated Enter key to submit.
    return Buffer.from(`${message}${CLAUDE_SUBMIT_KEY}`);
  }

  submitKey(): Buffer {
    return Buffer.from(CLAUDE_SUBMIT_KEY);
  }

  buildLaunchSpec(session: SessionRecord, initialPrompt?: string): ProviderLaunchSpec {
    // The session registry evaluates this call as the argument to its pty factory, so throwing here
    // fails the launch before any process is constructed. An omitted model is unsafe rather than
    // implicitly operator-selected: the recorded native default displayed Fable.
    const safety = evaluateClaudeLaunchSafety(this.id, session.model);
    if (!safety.safe) {
      throw new ClaudeLaunchSafetyError(safety.code);
    }

    const args = [
      "--session-id",
      session.id,
      "--name",
      session.name ?? session.id,
      ...claudePermissionArgs(
        session.sandbox,
        session.approvalMode,
        workspaceWritableRoots(session.workspace),
        this.options.guestWorkspaceMount === true && session.executor === "orbstack-container"
          && session.kind === "worker" && session.cwd === "/workspace",
      ),
    ];
    addClaudeNoSubagentArgs(
      args,
      session.kind === "orchestrator" ? CLAUDE_ORCHESTRATOR_TOOL_DENIALS : [],
    );
    // Forwarded only because the caller explicitly supplied it; Cyberdeck never chooses a model.
    if (session.model !== undefined) {
      args.push("--model", session.model);
    }
    if (session.effort !== undefined) {
      if (session.effort === "ultra" || session.effort === "persistent") throw new UnsupportedProviderEffortError(this.id);
      args.push("--effort", session.effort);
    }
    this.addProviderInstructions(args, session);
    this.addOrchestratorIsolation(args, session);
    this.addCyberdeckMcp(args, session);
    this.useMcpConfigFile(args, session);
    this.addLaunchSettings(args, session);
    if (initialPrompt !== undefined) {
      args.push("--", initialPrompt);
    }

    return {
      executable: "claude",
      args,
      cwd: session.cwd,
      env: this.launchEnvironment(session),
    };
  }

  buildResumeSpec(session: SessionRecord): ProviderLaunchSpec {
    const safety = evaluateClaudeLaunchSafety(this.id, session.model);
    if (!safety.safe) throw new ClaudeLaunchSafetyError(safety.code);

    const args = [
      "--resume",
      this.options.nativeSessionId ?? session.id,
      "--name",
      session.name ?? session.id,
      ...claudePermissionArgs(
        session.sandbox,
        session.approvalMode,
        workspaceWritableRoots(session.workspace),
        this.options.guestWorkspaceMount === true && session.executor === "orbstack-container"
          && session.kind === "worker" && session.cwd === "/workspace",
      ),
    ];
    addClaudeNoSubagentArgs(
      args,
      session.kind === "orchestrator" ? CLAUDE_ORCHESTRATOR_TOOL_DENIALS : [],
    );
    if (session.model !== undefined) args.push("--model", session.model);
    if (session.effort !== undefined) {
      if (session.effort === "ultra" || session.effort === "persistent") throw new UnsupportedProviderEffortError(this.id);
      args.push("--effort", session.effort);
    }
    this.addProviderInstructions(args, session);
    this.addOrchestratorIsolation(args, session);
    this.addCyberdeckMcp(args, session);
    this.useMcpConfigFile(args, session);
    this.addLaunchSettings(args, session);
    return {
      executable: "claude",
      args,
      cwd: session.cwd,
      env: this.launchEnvironment(session),
    };
  }

  /**
   * `ENABLE_TOOL_SEARCH` defers tool schemas and loads them on demand. This was previously forced
   * to `false` on the finding that 2.1.220 built the deferred index without MCP tools, leaving
   * `mcp__cyberdeck__*` registered but unreachable. That finding does not reproduce: against
   * 2.1.220 a `^mcp__` search returns all twelve, and 2.1.220's own model-facing guidance states
   * MCP schemas are deferred by default and that their deferred cost must not be counted against
   * them. The override was also inert — sessions launched with `false` ran with tool search on
   * regardless, since only `true`, `auto`, and `auto:N` are honored values.
   *
   * Forced to `true` rather than deleted, because absent it is decided optimistically: disabled off
   * a non-first-party `ANTHROPIC_BASE_URL`. An operator behind a proxy would get every schema
   * resident, which is the outcome deferral exists to avoid and the one that actually costs a
   * fleet orchestrator its context. Cyberdeck injects the server, so it owns the guarantee that the
   * cheap path is the one taken.
   *
   * Applies to workers too, and matters more for them: they inherit the operator's whole ambient set
   * and are the sessions with the most schemas to defer. `addOrchestratorIsolation` does not cover
   * this — `--setting-sources` drops user *settings*, while this arrives through process inheritance
   * and lands in every launched session regardless of scope.
   */
  private launchEnvironment(session: SessionRecord): NodeJS.ProcessEnv {
    return {
      ...sessionLaunchEnvironment(
        this.options.sourceEnvironment ?? process.env,
        this.id,
        session.cwd,
        session,
        {
          disableUpdates: true,
          enableToolSearch: session.kind !== undefined && this.options.mcp !== undefined,
        },
      ),
      ...CLAUDE_NO_SUBAGENT_ENV,
    };
  }

  private addProviderInstructions(args: string[], session: SessionRecord): void {
    if (session.providerInstructions === undefined) return;
    args.push("--append-system-prompt-file", this.instructionsPath(session));
  }

  async prepareLaunch(session: SessionRecord, _spec: ProviderLaunchSpec): Promise<void> {
    session.approvalMode = "auto";
    // Before any launch file: an untrusted cwd parks the session at the folder-trust dialog at
    // 0 turns, and a dialog that never appears beats any answering tool.
    await this.options.workspaceTrust?.(session.cwd);
    const writes: Promise<unknown>[] = [];
    if (session.providerInstructions !== undefined) {
      writes.push(writeSessionLaunchFile(
        session.id,
        "provider-instructions.txt",
        session.providerInstructions,
        this.options,
      ));
    }
    const launchSettings = this.launchSettings(session, await this.operatorVoice(session));
    if (launchSettings !== undefined) {
      writes.push(writeSessionLaunchFile(
        session.id,
        LAUNCH_SETTINGS_FILE,
        launchSettings,
        this.options,
      ));
    }
    if (session.kind !== undefined && this.options.mcp !== undefined) {
      // Both kinds launch against an exclusive config, so both read their own allowlist. Cyberdeck
      // is spread last: an allowlist entry named `cyberdeck` must never displace the control plane
      // the session's reporting and authority rest on.
      const allowlisted = await resolveAllowlistedMcpServers(
        session.kind,
        this.options.mcpAllowlist ?? {},
      );
      writes.push(writeSessionLaunchFile(
        session.id,
        "mcp-config.json",
        JSON.stringify({
          mcpServers: {
            ...allowlisted,
            cyberdeck: {
              type: "stdio",
              command: this.options.mcp.nodePath,
              args: [this.options.mcp.cliPath, "mcp", "--actor-session", session.id],
            },
          },
        }),
        this.options,
      ));
    }
    await Promise.all(writes);
  }

  async cleanupLaunch(session: SessionRecord): Promise<void> {
    await removeSessionLaunchFiles(session.id, this.options);
  }

  /**
   * An orchestrator's authority is Cyberdeck's own tools, so it launches against a bounded context
   * rather than whatever the operator happens to have installed. `--setting-sources project,local`
   * drops user scope, which is where the operator's skills, plugins and ambient MCP servers live —
   * the whole surface that once put ~86k tokens into a fleet orchestrator's prompt before its first
   * turn. It is orchestrator-only: workers keep the operator's skills and plugins, and dropping user
   * settings here is safe because Cyberdeck's own session-start hook is worker-scoped.
   * `--strict-mcp-config` is emitted next to the config it constrains, in `addCyberdeckMcp`, and is
   * not scoped this way — MCP servers are bounded for workers too.
   *
   * This deliberately does *not* pass `--disable-slash-commands`. `claude --help` describes that
   * flag as "Disable all skills", but measured against Claude Code 2.1.220 it empties the entire
   * command registry: the `init` event reports `slash_commands: []` and drops the `Skill` tool, so
   * built-ins go too and `/mcp` renders `No commands match "/mcp"`. `/mcp` is the only way to finish
   * a connector's OAuth flow, and `/context` and `/compact` are the operator's only manual levers
   * over the pressure this bound exists to manage, so an orchestrator cockpit without them is not
   * usable. Measured here (2.1.220, `-p`, prompt tokens for one trivial turn): ambient 13,003;
   * `--setting-sources project,local` 7,703; adding `--disable-slash-commands` 5,837. User scope is
   * worth 5,300 tokens and this code still excludes it; the flag's remaining 1,866 tokens are the
   * built-in command surface itself, under 1% of a 200k window, and are the operator's cockpit.
   *
   * Dropping user scope also drops the preferences Claude keeps there. The one that broke a feature
   * — `/voice` — is carried back through the launch settings file; see `ClaudeOperatorVoice`.
   */
  private addOrchestratorIsolation(args: string[], session: SessionRecord): void {
    if (session.kind !== "orchestrator") return;
    // Endpoint pinning makes RC available; the native flag also enables it on launch and resume.
    args.push("--remote-control", "--setting-sources", "project,local");
  }

  /**
   * `--mcp-config` *adds* to whatever MCP servers the operator has configured in `~/.claude.json`
   * rather than replacing them. `--strict-mcp-config` is what makes the injected config exclusive,
   * so a session's default tool surface is exactly Cyberdeck's own plus whatever the operator
   * allowlisted for that session kind in `resolveAllowlistedMcpServers`.
   *
   * The original rationale was token cost — the operator's entire ambient set arriving unbidden,
   * Linear alone contributing roughly fifty tool definitions. That is not what deferral does with
   * them: schemas are held behind tool search and cost their names, not their definitions, until
   * something searches. Exclusivity is kept for a different and still-live reason — an orchestrator
   * should hold the authority the operator granted it, not everything that happens to be installed
   * on the machine — which is why reopening it is an explicit per-server allowlist and not a
   * dropped flag.
   *
   * Workers are held to the same bound, and for a second reason: a worker used to inherit every
   * ambient server, so one stuck in `needs authentication` failed the session's every API call with
   * `Tool reference 'WaitForMcpServers' not found` (400). The whole fleet went down for servers no
   * worker was sent to use. What a worker does need — the `cyberdeck` server it reports through — is
   * injected here, and anything further is named in that kind's allowlist rather than inherited.
   *
   * Deliberately paired with the `--mcp-config` it constrains. Emitting the flag without a config
   * would leave the process with no MCP servers at all, which is a different outcome than the
   * isolation intended here.
   */
  private addCyberdeckMcp(args: string[], session: SessionRecord): void {
    if (session.kind === undefined || this.options.mcp === undefined) return;
    args.push("--mcp-config", JSON.stringify({
      mcpServers: {
        cyberdeck: {
          type: "stdio",
          command: this.options.mcp.nodePath,
          args: [this.options.mcp.cliPath, "mcp", "--actor-session", session.id],
        },
      },
    }));
    args.push("--strict-mcp-config");
  }

  private useMcpConfigFile(args: string[], session: SessionRecord): void {
    if (session.kind === undefined || this.options.mcp === undefined) return;
    const configIndex = args.lastIndexOf("--mcp-config") + 1;
    args[configIndex] = this.mcpConfigPath(session);
  }

  /**
   * Ask Claude to report which file its conversation is in, on every SessionStart.
   *
   * `/clear` starts a new native conversation under a new id while this process, its session record
   * and its actor binding all stay alive — so the transcript Cyberdeck was reading simply stops
   * growing and nothing fails. The hook's `clear` report is the only signal that names the new file
   * with the authority of the process that opened it (MIK-46).
   *
   * `--settings` *adds* a settings source, so the operator's own hooks still run. It is emitted for
   * every session kind, including a top-level one with no MCP server: transcript capture is not an
   * orchestration feature.
   *
   * The same file carries an orchestrator's first-party `ANTHROPIC_BASE_URL` pin, so an
   * orchestrator is launched with `--settings` even when no transcript hook is installable. See
   * `claudeLaunchSettings` for why the pin lives in command-line scope and nowhere lower.
   */
  private addLaunchSettings(args: string[], session: SessionRecord): void {
    if (this.launchSettings(session) === undefined) return;
    args.push("--settings", sessionLaunchFilePath(session.id, LAUNCH_SETTINGS_FILE, this.options));
  }

  private launchSettings(
    session: SessionRecord,
    operatorVoice?: ClaudeOperatorVoice,
  ): string | undefined {
    return claudeLaunchSettings({
      ...(this.transcriptHookInstallable()
        ? { transcriptHook: this.transcriptHookCommand(session) }
        : {}),
      ...(session.kind === "orchestrator" && this.transcriptHookInstallable()
        ? { noticeHook: this.transcriptHookCommand(session) }
        : {}),
      ...(operatorVoice === undefined ? {} : { operatorVoice }),
      orchestrator: session.kind === "orchestrator",
    });
  }

  /**
   * Read on every launch and resume, so a `/voice` change made in any ordinary session reaches an
   * orchestrator the next time it starts. See `ClaudeOperatorVoice` for why it is copied at all.
   */
  private async operatorVoice(session: SessionRecord): Promise<ClaudeOperatorVoice | undefined> {
    if (session.kind !== "orchestrator") return undefined;
    return readClaudeOperatorVoice(
      this.options.operatorSettingsPath
        ?? claudeUserSettingsPath(this.options.sourceEnvironment ?? process.env),
    );
  }

  private transcriptHookCommand(session: SessionRecord): ClaudeTranscriptHookCommand {
    return {
      nodePath: this.options.mcp!.nodePath,
      cliPath: this.options.mcp!.cliPath,
      sessionId: session.id,
      stateDirectory: this.options.stateDirectory!,
    };
  }

  private transcriptHookInstallable(): boolean {
    return this.options.mcp !== undefined && this.options.stateDirectory !== undefined;
  }

  private instructionsPath(session: SessionRecord): string {
    return sessionLaunchFilePath(session.id, "provider-instructions.txt", this.options);
  }

  private mcpConfigPath(session: SessionRecord): string {
    return sessionLaunchFilePath(session.id, "mcp-config.json", this.options);
  }
}
