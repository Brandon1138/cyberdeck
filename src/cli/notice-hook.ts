import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  AntigravityConversationBindingSchema,
  AntigravityHookConversationPayloadSchema,
} from "../domain/antigravity-conversation-binding.js";
import {
  NOTICE_FILE_NAME,
  NOTICE_SHOWN_FILE_NAME,
  NoticeFileSchema,
  NoticeShownFileSchema,
  noticeIsUnseen,
  renderNoticeHookOutput,
  type NoticeHookFormat,
} from "../domain/orchestrator-notice-file.js";

/** Where delivery writes an orchestrator session's notice files. One directory per session. */
export function orchestratorNoticeDirectory(stateDirectory: string, sessionId: string): string {
  return join(stateDirectory, "orchestrators", sessionId);
}

export interface NoticeHookRequest {
  sessionId: string;
  stateDirectory: string;
  format: NoticeHookFormat;
  hookEventName?: string;
  now?: () => string;
}

/**
 * The whole provider hook: read two small files, print at most one line, never fail.
 *
 * This runs inside the orchestrator's own provider process on every tool call, so its contract is
 * the fault-case table in the acceptance doc: a missing, stale, unreadable or malformed file is
 * "nothing to say", exit 0, empty stdout. It opens no socket. When it prints, it records the head
 * cursor it showed so the next call, and the broker's tool-result piggyback, do not repeat it.
 */
export async function runNoticeHook(request: NoticeHookRequest): Promise<string | undefined> {
  const directory = orchestratorNoticeDirectory(request.stateDirectory, request.sessionId);
  const notice = await readJson(join(directory, NOTICE_FILE_NAME), NoticeFileSchema);
  if (notice === undefined || notice.sessionId !== request.sessionId) return undefined;
  const shown = await readJson(join(directory, NOTICE_SHOWN_FILE_NAME), NoticeShownFileSchema);
  const now = request.now?.() ?? new Date().toISOString();
  if (!noticeIsUnseen(notice, shown, now)) return undefined;
  const output = renderNoticeHookOutput(request.format, notice.text, request.hookEventName);
  try {
    await writeFile(join(directory, NOTICE_SHOWN_FILE_NAME), JSON.stringify({
      schemaVersion: 1,
      cursor: notice.cursor,
      shownAt: now,
      via: request.format,
    }), { encoding: "utf8", mode: 0o600 });
  } catch {
    // The sidecar is a courtesy to the next call; failing to write it must not fail this one.
  }
  return output;
}

/**
 * Record an Antigravity session's native conversation id and transcript path from hook stdin.
 *
 * Uses the exact `threads/antigravity-conversations/<sessionId>.json` format read by the broker's
 * binding store. Skips rewriting when the recorded binding already matches so `PreInvocation`
 * stays cheap on every model call, and never throws inside a running provider session.
 */
export async function recordAntigravityConversationFromHook(input: {
  sessionId: string;
  stateDirectory: string;
  payload: string;
  now?: () => string;
}): Promise<boolean> {
  let raw: unknown;
  try {
    raw = JSON.parse(input.payload);
  } catch {
    return false;
  }
  const parsed = AntigravityHookConversationPayloadSchema.safeParse(raw);
  if (!parsed.success) return false;
  const directory = join(input.stateDirectory, "threads", "antigravity-conversations");
  const path = join(directory, `${encodeURIComponent(input.sessionId)}.json`);
  const existing = await readJson(path, AntigravityConversationBindingSchema);
  if (
    existing !== undefined
    && existing.nativeSessionId === parsed.data.conversationId
    && existing.transcriptPath === parsed.data.transcriptPath
    && existing.cwd === parsed.data.cwd
  ) {
    return false;
  }
  const binding = AntigravityConversationBindingSchema.parse({
    sessionId: input.sessionId,
    nativeSessionId: parsed.data.conversationId,
    transcriptPath: parsed.data.transcriptPath,
    cwd: parsed.data.cwd,
    observedAt: input.now?.() ?? new Date().toISOString(),
  });
  await mkdir(directory, { recursive: true, mode: 0o700 });
  const staging = `${path}.${process.pid}.tmp`;
  await writeFile(staging, `${JSON.stringify(binding)}\n`, { encoding: "utf8", mode: 0o600 });
  await rename(staging, path);
  return true;
}

async function readJson<T>(
  path: string,
  schema: { safeParse(value: unknown): { success: true; data: T } | { success: false } },
): Promise<T | undefined> {
  let raw: string;
  try {
    raw = await readFile(path, "utf8");
  } catch {
    return undefined;
  }
  try {
    const parsed = schema.safeParse(JSON.parse(raw));
    return parsed.success ? parsed.data : undefined;
  } catch {
    return undefined;
  }
}

