import { describe, expect, it } from "vitest";
import { describeBlockedModal } from "../../src/domain/modal-descriptor.js";
import { providerTerminalActivity } from "../../src/domain/terminal-replay.js";
import { terminalComposerState } from "../../src/runtime/composer-state.js";
import { frames } from "../fixtures/compact-trust.js";
import { answerWorkerModal } from "../../src/orchestration/session/worker-modal-answer.js";
import { exactTrustTarget } from "../../src/domain/folder-dialog.js";
import { CLAUDE_TRUST, CODEX_DIRECTORY_TRUST, codexRendered } from "../fixtures/provider-startup-dialogs.js";

it("never authorizes a legacy prompt from a stale path above the current question", () => {
  const cwd = "/Users/op/repos/api";
  expect(exactTrustTarget("codex", CODEX_DIRECTORY_TRUST, cwd)).toBe(true);
  expect(exactTrustTarget("codex", "> You are in " + cwd + "\n" + CODEX_DIRECTORY_TRUST.replace(cwd, "/other"), cwd)).toBe(false);
  const folder = cwd + "/worktrees/fix-races";
  expect(exactTrustTarget("claude", CLAUDE_TRUST, folder)).toBe(true);
  expect(exactTrustTarget("claude", CLAUDE_TRUST.replace(" Security guide", "/other"), folder)).toBe(false);
});

describe.each(["claude", "codex"] as const)("%s startup workspace trust", (provider) => {
  const [first, second] = frames[provider];
  it("recognizes both selections on a current screen and holds delivery", () => {
    for (const screen of [first, second]) {
      for (const paint of [screen, codexRendered(screen)]) {
        expect(providerTerminalActivity(provider, paint)).toBe("needs-input");
        expect(terminalComposerState(provider, paint)).toMatchObject({ modalOpen: true, occupied: false });
      }
      const modal = describeBlockedModal(provider, screen);
      expect(modal.kind).toBe("workspace-trust");
      expect(modal.answers.map(a => a.id)).toEqual(["trust", provider === "claude" ? "exit" : "decline"]);
      expect(modal.evidence).toContain("/repo/work tree");
    }
    expect(describeBlockedModal(provider, first).fingerprint).not.toBe(describeBlockedModal(provider, second).fingerprint);
  });

  it("rechecks the selected row and uses only the corresponding verified keys", () => {
    const writes: string[] = [];
    const answer = (seen: string, current: string) => answerWorkerModal(provider, describeBlockedModal(provider, current),
      { fingerprint: describeBlockedModal(provider, seen).fingerprint, answer: "trust" },
      { write: keys => writes.push(keys.toString()), resetStallObservation() {} });
    expect(answer(first, second).status).toBe("fingerprint-mismatch");
    expect(answer(first, first.replace("work tree", "work  tree")).status).toBe("fingerprint-mismatch");
    expect(writes).toEqual([]);
    for (const screen of [first, second]) expect(answer(screen, screen).status).toBe("pressed");
    expect(writes).toEqual(provider === "claude" ? ["\x1b[B\r", "\r"] : ["\r", "k\r"]);
  });

  it("refuses ambiguous highlights, switched rows, changed wording, stale and broadened paths", () => {
    const lines = first.split("\n");
    const switched = [...lines.slice(0, 3), lines[4], lines[3], ...lines.slice(5)].join("\n");
    for (const screen of [switched, first.replace(/[›❯]/u, ""), first.replace("\n  ", "\n❯ "),
      first.replace("Trust this folder?", "Trust this folder?\nTrust all hooks"),
      first.replace("/repo/work tree", "/repo"), first.replace("/repo/work tree", "/repo/work  tree"),
      first.replace("/repo/work tree", "/repo/work tree\n/repo"), first + "\n› Ask Codex to do anything\n? for shortcuts"]) {
      expect(exactTrustTarget(provider, screen, "/repo/work tree"), screen).toBe(false);
    }
    expect(describeBlockedModal(provider, switched).answers).toEqual([]);
    expect(describeBlockedModal(provider, first.replace(/[›❯]/u, "")).answers).toEqual([]);
    const ready = provider === "claude" ? "❯ \n⏵⏵ auto mode on (shift+tab to cycle)" : "› \n? for shortcuts";
    expect(providerTerminalActivity(provider, first + "\x1b[2J\x1b[H" + ready)).toBe("awaiting-input");
  });
});
