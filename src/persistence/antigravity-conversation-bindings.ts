import { readFileSync } from "node:fs";
import { readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  AntigravityConversationBindingSchema,
  type AntigravityConversationBinding,
  type AntigravityHookConversationPayload,
} from "../domain/antigravity-conversation-binding.js";
import { ensurePrivateDirectory } from "./private-files.js";

export interface AntigravityConversationBindingStoreOptions {
  now?: () => string;
}

/**
 * Where a Cyberdeck session's Antigravity conversation currently lives.
 *
 * Mirrors `ClaudeConversationBindingStore`: one private JSON file per Cyberdeck session id under
 * `threads/antigravity-conversations/`, written atomically by the short-lived hook process and read
 * by the broker for `--conversation` resume and observed-model reads.
 */
export class AntigravityConversationBindingStore {
  readonly directory: string;

  constructor(
    stateDirectory: string,
    private readonly options: AntigravityConversationBindingStoreOptions = {},
  ) {
    this.directory = join(stateDirectory, "threads", "antigravity-conversations");
  }

  async record(input: {
    sessionId: string;
    payload: AntigravityHookConversationPayload;
  }): Promise<AntigravityConversationBinding> {
    const existing = await this.read(input.sessionId);
    if (
      existing !== undefined
      && existing.nativeSessionId === input.payload.conversationId
      && existing.transcriptPath === input.payload.transcriptPath
      && existing.cwd === input.payload.cwd
    ) {
      return existing;
    }
    const binding = AntigravityConversationBindingSchema.parse({
      sessionId: input.sessionId,
      nativeSessionId: input.payload.conversationId,
      transcriptPath: input.payload.transcriptPath,
      cwd: input.payload.cwd,
      observedAt: this.options.now?.() ?? new Date().toISOString(),
    });
    await ensurePrivateDirectory(this.directory);
    const path = this.bindingPath(binding.sessionId);
    const staging = `${path}.${process.pid}.tmp`;
    await writeFile(staging, `${JSON.stringify(binding)}\n`, { mode: 0o600 });
    await rename(staging, path);
    return binding;
  }

  async read(sessionId: string): Promise<AntigravityConversationBinding | undefined> {
    return this.readPath(this.bindingPath(sessionId));
  }

  readSync(sessionId: string): AntigravityConversationBinding | undefined {
    let contents: string;
    try {
      contents = readFileSync(this.bindingPath(sessionId), "utf8");
    } catch {
      return undefined;
    }
    try {
      const parsed = AntigravityConversationBindingSchema.safeParse(JSON.parse(contents));
      return parsed.success ? parsed.data : undefined;
    } catch {
      return undefined;
    }
  }

  async revision(sessionId: string): Promise<number | undefined> {
    const stats = await stat(this.bindingPath(sessionId)).catch(
      (error: NodeJS.ErrnoException) => {
        if (error.code === "ENOENT") return undefined;
        throw error;
      },
    );
    return stats?.mtimeMs;
  }

  async remove(sessionId: string): Promise<void> {
    await rm(this.bindingPath(sessionId), { force: true });
  }

  async sessionsBoundTo(transcriptPath: string): Promise<string[]> {
    const bindings = await this.list();
    return bindings
      .filter((binding) => binding.transcriptPath === transcriptPath)
      .map((binding) => binding.sessionId);
  }

  /** Fail-closed transcript lookup: requires an exact cwd match and no competing claimant. */
  async resolveTranscriptPath(sessionId: string, cwd: string): Promise<string | undefined> {
    const binding = await this.read(sessionId);
    if (binding === undefined || binding.cwd !== cwd) return undefined;
    const claimants = await this.sessionsBoundTo(binding.transcriptPath);
    if (claimants.some((owner) => owner !== sessionId)) return undefined;
    return binding.transcriptPath;
  }

  async list(): Promise<AntigravityConversationBinding[]> {
    const entries = await readdir(this.directory).catch((error: NodeJS.ErrnoException) => {
      if (error.code === "ENOENT") return [];
      throw error;
    });
    const bindings: AntigravityConversationBinding[] = [];
    for (const entry of entries) {
      if (!entry.endsWith(".json")) continue;
      const binding = await this.readPath(join(this.directory, entry));
      if (binding !== undefined) bindings.push(binding);
    }
    return bindings;
  }

  private async readPath(path: string): Promise<AntigravityConversationBinding | undefined> {
    const contents = await readFile(path, "utf8").catch((error: NodeJS.ErrnoException) => {
      if (error.code === "ENOENT") return undefined;
      throw error;
    });
    if (contents === undefined) return undefined;
    try {
      const parsed = AntigravityConversationBindingSchema.safeParse(JSON.parse(contents));
      return parsed.success ? parsed.data : undefined;
    } catch {
      return undefined;
    }
  }

  private bindingPath(sessionId: string): string {
    return join(this.directory, `${encodeURIComponent(sessionId)}.json`);
  }
}
