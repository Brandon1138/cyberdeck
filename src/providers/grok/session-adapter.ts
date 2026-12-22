import { dirname, join } from "node:path";
import { readFileSync } from "node:fs";
import type { SessionRecord } from "../../domain/session.js";
import { resolveProviderPermissionPlan } from "../../domain/permission-resolution.js";
import { sessionLaunchEnvironment } from "../launch-environment.js";
import type { CyberdeckMcpLaunch, ProviderAdapter, ProviderLaunchSpec } from "../provider.js";
import { SessionResumeUnavailableError, UnsupportedProviderApprovalModeError, UnsupportedProviderEffortError } from "../session-adapter-errors.js";
import { removeSessionLaunchFiles, sessionLaunchFilePath, writeSessionLaunchFile, type SessionLaunchFilesOptions } from "../session-launch-files.js";
import { hasReplyPort, relayServer } from "../relay-reply.js";
import { boundId, type GrokConfig } from "./binding.js";

interface Options extends SessionLaunchFilesOptions {
  mcp: CyberdeckMcpLaunch;
  stateDirectory: string;
  sourceEnvironment?: Readonly<NodeJS.ProcessEnv>;
}

export class GrokProviderAdapter implements ProviderAdapter {
  readonly id = "grok";
  constructor(private readonly options: Options) {}

  private config(s: SessionRecord): GrokConfig {
    if (!/^[\w-]{1,128}$/u.test(s.id)) throw new Error("Invalid Grok Build session ID");
    if (s.effort !== undefined && !s.model) throw new UnsupportedProviderEffortError(this.id);
    if (s.approvalMode !== undefined && s.approvalMode !== "prompt") throw new UnsupportedProviderApprovalModeError(this.id);
    if (!s.model || !/^[a-zA-Z0-9][a-zA-Z0-9._:-]*$/u.test(s.model) || ["default", "constructor", "prototype"].includes(s.model)) {
      throw Object.assign(new Error("Choose an exact Grok Build model ID"), { code: "MODEL_ID_NOT_CANONICAL" });
    }
    const plan = resolveProviderPermissionPlan(this.id, { sandbox: s.sandbox, approvalMode: "prompt",
      writableRoots: s.workspace?.writableRoots ?? [] });
    if (!plan.ok) throw Object.assign(new Error(plan.message), { code: plan.code });
    const { mcp, stateDirectory } = this.options;
    return {
      id: s.id, cwd: s.cwd, kind: s.kind ?? null, sandbox: s.sandbox,
      ...(s.kind === "orchestrator" ? { generation: s.generation ?? 1,
        ...((s.generation ?? 1) === 1 && s.initialInstructionId ? { initialInstructionId: s.initialInstructionId } : {}) } : {}),
      model: s.model ?? null, effort: s.effort ?? null, instructions: s.providerInstructions ?? null,
      binding: join(stateDirectory, "grok", "bindings", s.id + ".json"),
      reply: s.sandbox === "read-only" && hasReplyPort(s.cwd) ? relayServer(s.cwd, mcp) : null,
      mcp: s.kind ? { command: mcp.nodePath, args: [mcp.cliPath, "mcp", "--actor-session", s.id] } : null,
    };
  }

  buildLaunchSpec(s: SessionRecord, prompt?: string): ProviderLaunchSpec {
    this.config(s);
    const { nodePath, cliPath } = this.options.mcp;
    return {
      executable: nodePath,
      args: [join(dirname(cliPath), "providers/grok/host.js"), sessionLaunchFilePath(s.id, "grok.json", this.options),
        "new", ...(prompt === undefined ? [] : [prompt])],
      cwd: s.cwd,
      env: sessionLaunchEnvironment(this.options.sourceEnvironment ?? process.env, this.id, s.cwd, s),
      sensitiveArgIndexes: prompt === undefined ? [] : [3],
    };
  }
  buildResumeSpec(s: SessionRecord): ProviderLaunchSpec {
    const config = this.config(s);
    try {
      boundId(config, JSON.parse(readFileSync(config.binding, "utf8")));
    } catch { throw new SessionResumeUnavailableError(this.id); }
    const spec = this.buildLaunchSpec(s);
    spec.args[2] = "resume";
    return spec;
  }
  async prepareLaunch(s: SessionRecord): Promise<void> {
    await writeSessionLaunchFile(s.id, "grok.json", JSON.stringify(this.config(s)), this.options);
  }
  async cleanupLaunch(s: SessionRecord): Promise<void> {
    if (/^[\w-]{1,128}$/u.test(s.id)) await removeSessionLaunchFiles(s.id, this.options);
  }
  submitInput(message: string): Buffer {
    return Buffer.from("CD1 " + Buffer.from(message).toString("base64") + "\r");
  }
}
