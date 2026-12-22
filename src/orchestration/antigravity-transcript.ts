import { join } from "node:path";

export const directory = (root: string, id: string) => join(root, "threads", "antigravity-results", id);

export function transcriptPaths(id: string): string[] {
  return ["antigravity-cli", "antigravity"].flatMap(app =>
    ["transcript.jsonl", "transcript_full.jsonl"].map(file =>
      join(".gemini", app, "brain", id, ".system_generated", "logs", file)));
}

export function sameQuestion(frame: string, input: string): boolean {
  const request = input.trim();
  if (!request) return false;
  if (frame.trim() === request) return true;
  // The CLI stores the same input wrapped separately from its generated metadata.
  const prefix = "<USER_REQUEST>\n", suffix = "\n</USER_REQUEST>";
  if (!frame.startsWith(prefix)) return false;
  const end = frame.indexOf(suffix, prefix.length);
  if (end < 0 || frame.slice(prefix.length, end).trim() !== request) return false;
  const extra = frame.slice(end + suffix.length);
  return /^(?:\n<ADDITIONAL_METADATA>\n[\s\S]*?\n<\/ADDITIONAL_METADATA>)?(?:\n<USER_SETTINGS_CHANGE>\n[\s\S]*?\n<\/USER_SETTINGS_CHANGE>)?\s*$/u.test(extra)
    && !extra.includes("<USER_REQUEST>");
}

export function inspect(bytes: Buffer) {
  let index = -1, turn = 0, start = 0;
  let question: string | undefined;
  let reply: { step: number; text: string; offset: number } | undefined;
  while (start < bytes.length) {
    const newline = bytes.indexOf(10, start);
    if (newline === -1) return;
    const frame = JSON.parse(bytes.toString("utf8", start, newline));
    if (!Number.isSafeInteger(frame.step_index) || frame.step_index <= index) return;
    index = frame.step_index;
    if (frame.type === "USER_INPUT") {
      if (frame.source !== "USER_EXPLICIT" || frame.status !== "DONE" || typeof frame.content !== "string" || !frame.content) return;
      turn++;
      question = frame.content;
      reply = undefined;
    } else if (frame.type === "PLANNER_RESPONSE") {
      reply = frame.source === "MODEL" && frame.status === "DONE"
        && typeof frame.content === "string" && frame.content.trim()
        ? { step: index, text: frame.content, offset: start } : undefined;
    }
    start = newline + 1;
  }
  if (question && reply?.step === index) return { question, turn, ...reply };
}
