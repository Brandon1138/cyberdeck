import { Command } from "commander";
import { describe, expect, it, vi } from "vitest";
import { addSessionOptions, sessionRequest, type StartOptions } from "../../src/cli/runtime.js";
import { ClaudeProviderAdapter } from "../../src/providers/claude.js";
import { verifyClaudeAuto } from "../../src/providers/claude/verify-auto.js";
import { ContainerProviderAdapter } from "../../src/runtime/execution/container-provider-adapter.js";
import { WORKER_PROVIDER_CAPABILITIES } from "../../src/orchestration/worker-capabilities.js";

const AUTO = "\x1b[2J\x1b[HClaude Code\x1b[4;1H❯ \x1b[5;1H────────────────\x1b[6;1H⏵⏵ auto mode on (shift+tab to cycle) ◈ max · /effort";
function fixture(...frames: string[]) {
  let index = 0;
  return {
    snapshot: () => Buffer.from(frames[Math.min(index, frames.length - 1)]!),
    wait: async () => { index += 1; },
    write: vi.fn(),
  };
}

describe("Claude native Auto", () => {
  it.each([
    "", "⏵⏵ auto mode on (shift+tab to cycle)", "❯ \n? for shortcuts",
    AUTO + "\x1b[2;1Hesc to interrupt", AUTO + "   plan mode on (shift+tab to cycle)",
    AUTO.replace("auto mode", "plan mode"), AUTO.replace("auto mode", "bypass permissions"),
    AUTO.replace("auto mode", "accept edits"), AUTO.replace("❯ ", "❯ unsent"),
    AUTO + "\x1b[2J\x1b[H❯ \n? for shortcuts", AUTO + "\r\nDo you trust this folder?",
    AUTO + "\x1b[6;1H\x1b[2K? for shortcuts", AUTO + "\r\n❯ \n? for shortcuts",
    AUTO + "\r\n⏸ plan mode on (shift+tab to cycle)",
  ])("holds the initial prompt when the new composer lacks stable Auto evidence %#", async (frame) => {
    const terminal = fixture(AUTO, frame);
    await expect(verifyClaudeAuto(terminal)).rejects.toMatchObject({ code: "PROVIDER_PERMISSION_MODE_NOT_APPLIED" });
    expect(terminal.write).not.toHaveBeenCalled();
  });

  it("uses the current ANSI-rendered footer through a container wrapper", async () => {
    const adapter = new ContainerProviderAdapter(new ClaudeProviderAdapter(), "/fixture");
    const terminal = fixture("Loading…", AUTO);
    await adapter.verifyLaunch(terminal);
    expect(terminal.write).not.toHaveBeenCalled();
    await adapter.verifyLaunch(fixture(AUTO.replace("⏵⏵ ", "")));
    await expect(adapter.verifyLaunch(fixture(AUTO.replace("auto mode", "plan mode"))))
      .rejects.toMatchObject({ code: "PROVIDER_PERMISSION_MODE_NOT_APPLIED" });
  });

  it("rechecks the footer immediately before the deferred prompt", async () => {
    const adapter = new ClaudeProviderAdapter();
    const terminal = fixture(AUTO, AUTO, AUTO.replace("auto mode", "plan mode"));
    await adapter.verifyLaunch(terminal);
    await expect(adapter.submitInputToTerminal("first prompt", terminal))
      .rejects.toMatchObject({ code: "PROVIDER_PERMISSION_MODE_NOT_APPLIED" });
    await expect(adapter.submitInputToTerminal("unsafe \x1b[201~", terminal))
      .rejects.toMatchObject({ code: "INVALID_REQUEST" });
    expect(terminal.write).not.toHaveBeenCalled();
  });

  it("preserves explicit sandbox choices on both CLI entry points and leaves other providers alone", () => {
    const request = (provider: string, args: string[] = [], parent?: string) => {
      const cli = addSessionOptions(new Command(), !parent);
      cli.parse(["--provider", provider, "--cwd", "/fixture", "--model", "opus", ...args], { from: "user" });
      return sessionRequest(cli.opts<StartOptions>(), parent);
    };
    for (const parent of [undefined, "11111111-1111-4111-8111-111111111111"]) {
      expect(request("claude", [], parent)).toMatchObject({ sandbox: "workspace-write", approvalMode: "auto" });
      expect(request("claude", ["--sandbox", "read-only", "--approval-mode", "prompt"], parent))
        .toMatchObject({ sandbox: "read-only", approvalMode: "auto" });
      expect(request("codex", [], parent)).toMatchObject({ sandbox: "read-only" });
    }
    expect(WORKER_PROVIDER_CAPABILITIES.find((entry) => entry.provider === "claude")?.approvalModes).toEqual(["auto"]);
  });
});
