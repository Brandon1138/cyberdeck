import { markerTerminalActivity, replayMarkerSource } from "../../domain/terminal-replay.js";
import type { ProviderSessionTerminal } from "../../orchestration/session/provider-ports.js";
import { frameInputReady } from "../../runtime/composer-state.js";
import { ProviderPermissionModeNotAppliedError } from "../session-adapter-errors.js";

// A launch flag is a request. Only the current composer footer on this process is evidence.
// In particular, resume may repaint history containing an old footer or quoted UI text.
function observedMode(replay: Buffer): "auto" | "other" | undefined {
  const markers = replayMarkerSource(replay.toString("utf8"));
  const frame = markers.currentScreen?.()?.text;
  if (!frame || !frameInputReady("claude", frame)
    || markerTerminalActivity("claude", markers) !== "awaiting-input") return undefined;
  let mode: "auto" | "other" | undefined;
  for (const raw of frame.split("\n").reverse()) {
    const line = raw.trim();
    if (/^(?:[│┃┆┊║▌▏▕]\s*)?❯/u.test(line)) return mode;
    if (/^[─━═╭╮╰╯┌┐└┘]*$/u.test(line)) continue;
    if (mode !== undefined) return "other";
    if (/\b(?:plan mode|accept edits|bypass permissions|manual mode) on\b/iu.test(line)) return "other";
    mode = /^(?:⏵⏵\s+)?auto mode on \(shift\+tab to cycle\)(?:\s|$)/iu.test(line) ? "auto" : "other";
  }
  return undefined;
}

export async function verifyClaudeAuto(terminal: Pick<ProviderSessionTerminal, "snapshot" | "wait">): Promise<void> {
  let previous: ReturnType<typeof observedMode>;
  let replay: Buffer | undefined;
  let mode: ReturnType<typeof observedMode>;
  for (let attempt = 0; attempt <= 150; attempt++) {
    if (attempt > 0) await terminal.wait(100);
    const current = terminal.snapshot();
    if (!replay?.equals(current)) {
      replay = current;
      mode = observedMode(current);
    }
    if (mode === "auto" && previous === "auto") return;
    if (mode === "other" && previous === "other") {
      throw new ProviderPermissionModeNotAppliedError("Claude did not enter native Auto. Check the CLI and model's Auto availability.");
    }
    previous = mode;
  }
  throw new ProviderPermissionModeNotAppliedError("Claude native Auto could not be verified on a ready composer within 15 seconds. Check startup dialogs and Auto availability.");
}
