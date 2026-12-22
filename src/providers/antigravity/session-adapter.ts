import type { SessionRecord } from "../../domain/session.js";
import { AntigravityConversationBindingStore } from "../../persistence/antigravity-conversation-bindings.js";
import type { CyberdeckMcpLaunch, ProviderAdapter, ProviderLaunchSpec } from "../provider.js";
import {
  SessionResumeUnavailableError,
  UnsupportedProviderApprovalModeError,
} from "../session-adapter-errors.js";
import { buildAntigravityInteractiveCommand } from "./commands.js";
import {
  antigravityMcpHostPaths,
  writeAntigravityHooks,
  writeAntigravityMcpHost,
} from "./mcp-hosting.js";
import { AntigravityWorkspaceTrust, type AntigravityWorkspaceTrustOptions } from "./workspace-trust.js";
import { hasReplyPort } from "../relay-reply.js";
import { sessionLaunchEnvironment } from "../launch-environment.js";
import {
  removeSessionLaunchFiles,
  type SessionLaunchFilesOptions,
} from "../session-launch-files.js";

export interface AntigravityProviderAdapterOptions
  extends AntigravityWorkspaceTrustOptions, SessionLaunchFilesOptions {
  mcp?: CyberdeckMcpLaunch;
  /** Broker state root for conversation bindings and orchestrator notice files. */
  stateDirectory?: string;
  sourceEnvironment?: Readonly<NodeJS.ProcessEnv>;
  conversations?: Pick<AntigravityConversationBindingStore, "readSync">;
}

/** Broker-owned interactive Antigravity session using agy's documented interactive flags. */
export class AntigravityProviderAdapter implements ProviderAdapter {
  readonly id = "antigravity" as const;
  private readonly workspaceTrust: AntigravityWorkspaceTrust;
  private readonly conversations: Pick<AntigravityConversationBindingStore, "readSync"> | undefined;

  constructor(private readonly options: AntigravityProviderAdapterOptions = {}) {
    this.workspaceTrust = new AntigravityWorkspaceTrust(options);
    this.conversations = options.conversations ?? (
      options.stateDirectory === undefined
        ? undefined
        : new AntigravityConversationBindingStore(options.stateDirectory)
    );
  }

  buildLaunchSpec(session: SessionRecord, initialPrompt?: string): ProviderLaunchSpec {
    return this.interactiveSpec(session, initialPrompt, undefined);
  }

  async prepareLaunch(session: SessionRecord): Promise<void> {
    await this.workspaceTrust.trust(session.cwd);
    if (this.hostsMcp(session)) {
      await writeAntigravityMcpHost(session, this.options.mcp!, this.options);
    }
    await writeAntigravityHooks(
      session,
      this.options.mcp,
      this.options.stateDirectory,
      this.options,
    );
  }

  async cleanupLaunch(session: SessionRecord): Promise<void> {
    await removeSessionLaunchFiles(session.id, this.options);
  }

  buildResumeSpec(session: SessionRecord): ProviderLaunchSpec {
    const binding = this.conversations?.readSync(session.id);
    if (binding === undefined || binding.cwd !== session.cwd) {
      throw new SessionResumeUnavailableError(this.id);
    }
    return this.interactiveSpec(session, undefined, binding.nativeSessionId);
  }

  submitInput(message: string): Buffer {
    return Buffer.from(`${message}\r`);
  }

  private hostsMcp(session: SessionRecord): boolean {
    return this.options.mcp !== undefined &&
      (session.kind !== undefined || (session.sandbox === "read-only" && hasReplyPort(session.cwd)));
  }

  private interactiveSpec(
    session: SessionRecord,
    initialPrompt: string | undefined,
    conversationId: string | undefined,
  ): ProviderLaunchSpec {
    if (session.approvalMode === "auto") throw new UnsupportedProviderApprovalModeError(this.id);
    const source = this.options.sourceEnvironment ?? process.env;
    const hosted = this.hostsMcp(session);
    const paths = hosted ? antigravityMcpHostPaths(session.id, this.options) : undefined;
    const command = buildAntigravityInteractiveCommand({
      provider: session.provider,
      cwd: session.cwd,
      sandbox: session.sandbox,
      ...(session.model === undefined ? {} : { model: session.model }),
      ...(session.effort === undefined ? {} : { effort: session.effort }),
    }, {
      ...(initialPrompt === undefined ? {} : { initialPrompt }),
      ...(conversationId === undefined ? {} : { conversationId }),
      ...(paths === undefined ? {} : {
        hostDirectory: paths.hostDirectory,
        settingsPath: paths.settingsPath,
      }),
      ...(hosted && session.kind === "orchestrator" ? { remoteControl: true } : {}),
      sourceEnvironment: source,
    });
    return {
      ...command,
      env: sessionLaunchEnvironment(source, this.id, session.cwd, session),
    };
  }
}
