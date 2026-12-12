import { execFile } from "node:child_process";
import { closeSync, openSync, readSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { createRequire } from "node:module";
import { join } from "node:path";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";
import type { CyberdeckMcpLaunch, ProviderAdapter, ProviderLaunchSpec } from "./provider.js";
import type { SessionRecord } from "../domain/session.js";
import { providerImageLaunchArgs } from "./image-input.js";
import { sessionLaunchEnvironment } from "./launch-environment.js";
import { cavemanWorkerPolicy } from "./worker-mode.js";
import { CODEX_ORCHESTRATOR_CONFIG_ARGS } from "./codex-orchestrator-config.js";
import { resolveProviderPermissionPlan } from "../domain/permission-resolution.js";
import { workspaceWritableRoots } from "../domain/worker-workspace.js";
import type { CodexOrchestratorHomePort } from "./codex/orchestrator-home.js";
import { codexDeveloperInstructions, codexSessionClaims } from "./codex/native-session-identity.js";
import type { CodexConversationBindingStore } from "../persistence/codex-conversation-bindings.js";
import { readCodexDeveloperInstructions, type CodexDeveloperInstructionsReader } from "./codex/effective-instructions.js";

const remoteLauncher = fileURLToPath(new URL(import.meta.url.endsWith(".ts")
  ? "./codex/remote-mcp-launch.ts" : "./codex/remote-mcp-launch.js", import.meta.url));

/**
 * Codex workers name both permission dimensions independently. Top-level orchestrators use the
 * provider's reviewed `--approve-for-me` preset. Both paths still come from the shared resolver so
 * the stored request and the provider-native launch cannot disagree about what was granted.
 */
function codexPermissionArgs(session: SessionRecord): string[] {
  const plan = resolveProviderPermissionPlan("codex", {
    sandbox: session.sandbox,
    approvalMode: session.approvalMode,
    writableRoots: workspaceWritableRoots(session.workspace),
    codexApproveForMe: session.kind === "orchestrator",
  });
  if (!plan.ok) throw Object.assign(new Error(plan.message), { code: plan.code });
  return [...plan.value.args];
}

export class CodexResumeError extends Error {
  readonly code = "SESSION_RESUME_UNAVAILABLE";

  constructor(message: string) {
    super(message);
    this.name = "CodexResumeError";
  }
}

export interface CodexProviderAdapterOptions {
  sessionsDirectory?: string;
  /** Explicit execution-owned conversation binding. No cwd/time inference is permitted. */
  nativeSessionId?: string;
  codexConversations?: CodexConversationBindingStore;
  mcp?: CyberdeckMcpLaunch;
  sourceEnvironment?: Readonly<NodeJS.ProcessEnv>;
  runCommand?: CodexCommandRunner;
  orchestratorHome?: CodexOrchestratorHomePort;
  /**
   * Pre-spawn workspace trust for the session cwd. The broker supplies a policy-gated hook — trust
   * is written only for repositories the operator granted (`cyberdeck modal-answers on`), so the
   * adapter never decides trust on its own. Omitted, the folder-trust dialog surfaces as before.
   */
  workspaceTrust?: (cwd: string) => Promise<void>;
  resolveDeveloperInstructions?: CodexDeveloperInstructionsReader;
}

export type CodexCommandRunner = (
  executable: string,
  args: readonly string[],
  options: { cwd: string; env: NodeJS.ProcessEnv },
) => Promise<string>;

const execFileAsync = promisify(execFile);
const CODEX_REMOTE_ADDRESS = "unix://";
const MAX_CODEX_COMMAND_ERROR = 2_000;

const runCodexCommand: CodexCommandRunner = async (executable, args, options) => {
  const { stdout } = await execFileAsync(executable, [...args], {
    cwd: options.cwd,
    env: options.env,
    timeout: 30_000,
    maxBuffer: 1024 * 1024,
  });
  return stdout;
};

const CODEX_SUBMIT_KEY = "\u001b[13u";
const PASTE_START = "\u001b[200~";
const PASTE_END = "\u001b[201~";

/** Idempotent: a caller that already framed the body (the container adapter) is not framed twice. */
function framedAsPaste(message: string): string {
  return message.startsWith(PASTE_START) && message.endsWith(PASTE_END)
    ? message
    : `${PASTE_START}${message}${PASTE_END}`;
}

export class CodexProviderAdapter implements ProviderAdapter {
  readonly id = "codex" as const;

  constructor(private readonly options: CodexProviderAdapterOptions = {}) {}

  submitInput(message: string): Buffer {
    // Codex groups keystrokes that arrive faster than a person types into a paste burst and turns
    // the Enter inside that burst into a newline (`tui/src/bottom_pane/paste_burst.rs`: three
    // characters under 8 ms apart start one, and Enter is suppressed for 120 ms after it ends). A
    // single PTY write is always that fast, so the whole instruction used to land in the composer
    // with its Enter eaten. Explicit bracketed-paste framing bypasses the heuristic: the TUI takes
    // the body as one paste event, and the negotiated Kitty Enter (CSI 13 u) then submits it. A
    // literal CR/LF would only edit the composer.
    return Buffer.from(`${framedAsPaste(message)}${CODEX_SUBMIT_KEY}`);
  }

  submitKey(): Buffer {
    return Buffer.from(CODEX_SUBMIT_KEY);
  }

  buildLaunchSpec(session: SessionRecord, initialPrompt?: string): ProviderLaunchSpec {
    const args = [
      "--no-alt-screen",
      "-C",
      session.cwd,
      ...this.startupArgs(session),
      ...codexPermissionArgs(session),
    ];
    if (session.model !== undefined) {
      args.push("-m", session.model);
    }
    if (session.effort !== undefined) {
      args.push("-c", `model_reasoning_effort=${JSON.stringify(session.effort)}`);
    }
    this.addProviderInstructions(args, session);
    this.addCyberdeckMcp(args, session);
    // `-i` attaches to the *initial* prompt, which is the only prompt a launch has. Resume takes no
    // image because there is no initial prompt left to attach one to; a later image is the
    // provider's own paste, not ours to forge.
    args.push(...providerImageLaunchArgs(this.id, session.imageAttachments ?? []));
    if (initialPrompt !== undefined) {
      args.push("--", initialPrompt);
    }

    return {
      executable: "codex",
      args,
      cwd: session.cwd,
      env: this.launchEnvironment(session),
    };
  }

  private launchEnvironment(session: SessionRecord): NodeJS.ProcessEnv {
    const environment = sessionLaunchEnvironment(
      this.options.sourceEnvironment ?? process.env,
      this.id,
      session.cwd,
      session,
    );
    if (session.kind === "orchestrator" && this.options.orchestratorHome !== undefined) {
      environment.CODEX_HOME = this.options.orchestratorHome.directory;
    }
    return environment;
  }

  buildResumeSpec(session: SessionRecord): ProviderLaunchSpec {
    const nativeSessionId = this.options.nativeSessionId ?? this.findNativeSessionId(session);
    const args = [
      "resume",
      "--no-alt-screen",
      "-C",
      session.cwd,
      ...this.startupArgs(session),
      ...codexPermissionArgs(session),
    ];
    if (session.model !== undefined) args.push("-m", session.model);
    if (session.effort !== undefined) {
      args.push("-c", `model_reasoning_effort=${JSON.stringify(session.effort)}`);
    }
    this.addProviderInstructions(args, session);
    this.addCyberdeckMcp(args, session);
    args.push(nativeSessionId);
    return {
      executable: "codex",
      args,
      cwd: session.cwd,
      env: this.launchEnvironment(session),
    };
  }

  /**
   * Codex Remote Control is hosted by its managed app-server daemon. Starting it is idempotent, so
   * every orchestrator launch and resume can establish the prerequisite before the remote TUI
   * connects. The broker supplies a separate home so desktop keeps its own RC ownership. Workers
   * remain direct provider processes and never touch the orchestrator daemon.
   */
  async prepareLaunch(session: SessionRecord, spec: ProviderLaunchSpec): Promise<void> {
    // Before anything else: an untrusted cwd parks the session at Codex's folder-trust dialog at
    // 0 turns, and a dialog that never appears beats any answering tool.
    await this.options.workspaceTrust?.(session.cwd);
    if (session.kind !== "orchestrator") {
      await this.prepareIdentity(session, spec);
      return;
    }
    try {
      await this.options.orchestratorHome?.prepare();
      const stdout = await (this.options.runCommand ?? runCodexCommand)(
        "codex",
        ["remote-control", "start", "--json"],
        { cwd: spec.cwd, env: spec.env },
      );
      // The native CLI exits successfully even when its connection attempt times out. A running
      // local daemon is not proof of phone access; do not open an orchestrator without ready RC.
      const result = JSON.parse(stdout) as { status?: unknown } | null;
      if (result?.status !== "connected") {
        throw new Error(
          `connection is ${String(result?.status ?? "unknown")}; check the Codex daemon's RC status`
            + " and whether another app already owns this installation's remote connection",
        );
      }
    } catch (cause) {
      const detail = codexCommandFailure(cause);
      throw Object.assign(
        new Error(
          `Could not start Codex Remote Control${detail === undefined ? "" : `: ${detail}`}`
            + ` (orchestrator ${session.id})`,
          { cause },
        ),
        { code: "CODEX_REMOTE_CONTROL_UNAVAILABLE" },
      );
    }
    await this.prepareIdentity(session, spec);
    // Identity is required even without MCP (including the isolated acceptance runner).
    // The PTY owns this launcher and bridge, so a broker restart leaves both alive.
    if (spec.args.includes(remoteLauncher)) return;
    const loader = remoteLauncher.endsWith(".ts") ? ["--import", createRequire(import.meta.url).resolve("tsx")] : [];
    const mcp = this.options.mcp;
    spec.args.unshift(...loader, remoteLauncher, "--actor-session", session.id,
      ...(mcp === undefined ? [] : ["--mcp-node", mcp.nodePath, "--mcp-cli", mcp.cliPath]), "--");
    spec.executable = mcp?.nodePath ?? process.execPath;
  }

  private startupArgs(session: SessionRecord): string[] {
    // A marketplace refresh can invalidate trust between any two launches. Never request
    // an interactive decision (or grant trust) on the unattended path.
    const args = ["--disable", "hooks"];
    if (session.kind === "orchestrator") {
      args.push("--remote", CODEX_REMOTE_ADDRESS, ...CODEX_ORCHESTRATOR_CONFIG_ARGS);
    } else {
      // The interactive daemon may have hooks enabled. Sharing it then prompts the worker
      // to restart the operator's daemon with incompatible feature settings.
      args.push("--no-daemon");
    }
    return args;
  }

  private instructions(session: SessionRecord, inherited?: string): string {
    const policy = session.kind !== "orchestrator" && session.workerMode === "caveman"
      && session.executor !== "orbstack-container" ? cavemanWorkerPolicy(this.options.sourceEnvironment) : undefined;
    return codexDeveloperInstructions(session.id, policy === undefined ? inherited
      : [inherited, policy].filter(Boolean).join("\n\n"));
  }

  private addProviderInstructions(args: string[], session: SessionRecord): void {
    // An implicit override would erase inherited instructions. Resolve them at pre-spawn instead.
    if (session.providerInstructions === undefined) return;
    args.push("-c", `developer_instructions=${JSON.stringify(
      this.instructions(session, session.providerInstructions),
    )}`);
    session.codexActorMarker = true;
  }

  private async prepareIdentity(session: SessionRecord, spec: ProviderLaunchSpec): Promise<void> {
    if (spec.args.includes(remoteLauncher)) return;
    // A container owns a private native source; never load the host's instructions into it.
    if (session.providerInstructions !== undefined || session.executor === "orbstack-container") return;
    const inherited = await (this.options.resolveDeveloperInstructions ?? readCodexDeveloperInstructions)({
      cwd: spec.cwd, env: spec.env,
    });
    const override = `developer_instructions=${JSON.stringify(this.instructions(session, inherited))}`;
    const positional = spec.args.indexOf("--");
    const existing = spec.args.findIndex((value, index) => (positional < 0 || index < positional)
      && (spec.args[index - 1] === "-c" || spec.args[index - 1] === "--config")
      && value.startsWith("developer_instructions="));
    if (existing >= 0) spec.args[existing] = override;
    else {
      spec.args.splice(positional >= 0 ? positional : spec.args[0] === "resume" ? spec.args.length - 1 : spec.args.length,
        0, "-c", override);
    }
    session.codexActorMarker = true;
  }

  private addCyberdeckMcp(args: string[], session: SessionRecord): void {
    if (session.kind === undefined || this.options.mcp === undefined) return;
    args.push(
      "-c",
      `mcp_servers.cyberdeck.command=${JSON.stringify(this.options.mcp.nodePath)}`,
      "-c",
      `mcp_servers.cyberdeck.args=${JSON.stringify([
        this.options.mcp.cliPath,
        "mcp",
        "--actor-session",
        session.id,
      ])}`,
    );
  }

  private findNativeSessionId(session: SessionRecord): string {
    const bindings = this.options.codexConversations;
    const unavailable = () => new CodexResumeError(
      `The exact Codex conversation binding for Cyberdeck thread ${session.id} is unavailable`,
    );
    const readBindings = <T>(read: (store: CodexConversationBindingStore) => T): T | undefined => {
      if (!bindings) return undefined;
      try { return read(bindings); }
      catch (cause) { throw Object.assign(unavailable(), { cause }); }
    };
    const lookup = readBindings(store => store.lookupSync(session.id));
    const binding = lookup?.binding;
    if (binding || lookup?.invalid) {
      const header = binding && !lookup?.conflict ? readSessionHeader(binding.transcriptPath) : undefined;
      if (binding && binding.cwd === session.cwd && header?.metadata.id === binding.nativeSessionId
        && header.metadata.cwd === session.cwd
        && (header.claims.size === 0 || header.claims.size === 1 && header.claims.has(session.id))) {
        const afterHeader = readBindings(store => store.lookupSync(session.id));
        if (afterHeader?.binding === binding && !afterHeader.conflict) return binding.nativeSessionId;
      }
      throw unavailable();
    }
    const sessionsDirectory = this.options.sessionsDirectory
      ?? join(
        (this.options.sourceEnvironment ?? process.env).CODEX_HOME ?? join(homedir(), ".codex"),
        "sessions",
      );
    const createdAt = Date.parse(session.createdAt);
    const candidates: string[] = [];
    const owners = new Map<string, Set<string>>();

    for (const dayDirectory of candidateDayDirectories(sessionsDirectory, createdAt)) {
      let entries;
      try {
        entries = readdirSync(dayDirectory, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const entry of entries) {
        if (!entry.isFile() || !entry.name.endsWith(".jsonl")) continue;
        const path = join(dayDirectory, entry.name);
        const header = readSessionHeader(path);
        const metadata = header?.metadata;
        if (metadata === undefined || metadata.cwd !== session.cwd) continue;
        const claims = header!.claims;
        const nativeOwners = owners.get(metadata.id) ?? new Set<string>();
        for (const claim of claims) nativeOwners.add(claim);
        owners.set(metadata.id, nativeOwners);
        if (claims.size === 1 && claims.has(session.id)) candidates.push(metadata.id);
      }
    }

    if (candidates.length !== 1 || owners.get(candidates[0]!)?.size !== 1
      || readBindings(store => store.canClaimSync(session.id, candidates[0]!)) === false) {
      throw new CodexResumeError(
        `Could not identify one exact provider-native Codex conversation for Cyberdeck thread ${session.id}`,
      );
    }
    return candidates[0]!;
  }
}

function codexCommandFailure(cause: unknown): string | undefined {
  const output = typeof cause === "object" && cause !== null
    ? cause as { stderr?: unknown; stdout?: unknown }
    : {};
  const value = [output.stderr, output.stdout, cause instanceof Error ? cause.message : String(cause)]
    .find((candidate) => typeof candidate === "string" && candidate.trim() !== "");
  // Fleet's notice is one row. Keep the cause ahead of the UUID and collapse line breaks so the
  // native error survives that row's clipping, including JSON errors written only to stdout.
  const detail = typeof value === "string"
    ? value.trim().replace(/\s+/gu, " ").slice(0, MAX_CODEX_COMMAND_ERROR)
    : "";
  return detail === "" ? undefined : detail;
}

function candidateDayDirectories(root: string, timestamp: number): string[] {
  const directories = new Set<string>();
  for (const offset of [-86_400_000, 0, 86_400_000]) {
    const date = new Date(timestamp + offset);
    directories.add(join(
      root,
      String(date.getUTCFullYear()),
      String(date.getUTCMonth() + 1).padStart(2, "0"),
      String(date.getUTCDate()).padStart(2, "0"),
    ));
  }
  return [...directories];
}

interface CodexSessionHeader {
  metadata: { id: string; timestamp: string; cwd: string };
  claims: Set<string>;
}

/** Synchronous resume never scans a growing rollout. Late markers require a durable binding. */
function readSessionHeader(path: string): CodexSessionHeader | undefined {
  let descriptor: number | undefined;
  try {
    descriptor = openSync(path, "r");
    const buffer = Buffer.alloc(64 * 1024);
    const bytesRead = readSync(descriptor, buffer, 0, buffer.length, 0);
    const lines = buffer.subarray(0, bytesRead).toString("utf8").split("\n");
    // The trailing line may be cut by either the bound or a provider write. It has no authority.
    lines.pop();
    const firstLine = lines[0];
    if (firstLine === undefined || firstLine === "") return undefined;
    const frame = JSON.parse(firstLine) as {
      type?: unknown;
      payload?: { id?: unknown; timestamp?: unknown; cwd?: unknown; originator?: unknown; source?: unknown };
    };
    const payload = frame.payload;
    if (
      frame.type !== "session_meta"
      || payload?.originator !== "codex-tui"
      || (typeof payload.source === "object" && payload.source !== null && "subagent" in payload.source)
      || typeof payload.id !== "string"
      || typeof payload.timestamp !== "string"
      || typeof payload.cwd !== "string"
    ) return undefined;
    return { metadata: { id: payload.id, timestamp: payload.timestamp, cwd: payload.cwd },
      claims: new Set(lines.slice(1).flatMap(codexSessionClaims)) };
  } catch {
    return undefined;
  } finally {
    if (descriptor !== undefined) closeSync(descriptor);
  }
}
