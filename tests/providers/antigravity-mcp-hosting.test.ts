import { mkdtemp, readFile, stat, writeFile, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { SessionRecord } from "../../src/domain/session.js";
import { AntigravityProviderAdapter } from "../../src/providers/antigravity/session-adapter.js";
import {
  ANTIGRAVITY_CYBERDECK_MCP_PERMISSION,
  antigravityMcpHostPaths,
} from "../../src/providers/antigravity/mcp-hosting.js";
import { AntigravityConversationBindingStore } from "../../src/persistence/antigravity-conversation-bindings.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { runNoticeHookEntry } from "../../src/cli/notice-hook-entry.js";

const tempDirs: string[] = [];
async function makeTempDir(prefix: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  await Promise.all(tempDirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

const SESSION_ID = "11111111-1111-4111-8111-111111111111";

function sessionRecord(overrides: Partial<SessionRecord> = {}): SessionRecord {
  return {
    id: SESSION_ID,
    provider: "antigravity",
    cwd: "/tmp/repo",
    sandbox: "read-only",
    approvalMode: "prompt",
    model: "gemini-4-neon-high",
    effort: "high",
    kind: "orchestrator",
    role: "orchestrator",
    executionState: "starting",
    attentionState: "none",
    attachmentState: "detached",
    detached: true,
    generation: 1,
    createdAt: "2026-12-18T16:00:00.000Z",
    updatedAt: "2026-12-18T16:00:00.000Z",
    exitCode: null,
    providerInstructions: "You are a Cyberdeck orchestrator.",
    ...overrides,
  } as SessionRecord;
}

describe("Antigravity MCP hosting, hooks, resume, and observed model", () => {
  it("injects session-scoped MCP, rules, hooks, settings, and --remote-control for orchestrators", async () => {
    const root = await makeTempDir("agy-mcp-");
    const launchDir = join(root, "launch");
    const stateDir = join(root, "state");
    const settingsPath = join(root, "agy-settings.json");
    const workDir = join(root, "work");
    await mkdir(workDir, { recursive: true });

    const adapter = new AntigravityProviderAdapter({
      mcp: { nodePath: "/usr/local/bin/node", cliPath: "/opt/cyberdeck/dist/src/cli.js" },
      stateDirectory: stateDir,
      directory: launchDir,
      settingsPath,
      sourceEnvironment: { PATH: "/usr/bin:/bin", HOME: root },
    });

    const record = sessionRecord({ cwd: workDir });
    const spec = adapter.buildLaunchSpec(record, "Brief for peer");
    const paths = antigravityMcpHostPaths(SESSION_ID, { directory: launchDir });

    expect(spec.executable).toBe("agy");
    expect(spec.args).toEqual([
      "--prompt-interactive",
      "Brief for peer",
      "--mode",
      "auto",
      "--sandbox",
      "--no-server",
      "--settings",
      paths.settingsPath,
      "--add-dir",
      paths.hostDirectory,
      "--remote-control",
      "--model",
      "gemini-4-neon-high",
      "--effort",
      "high",
    ]);

    await adapter.prepareLaunch(record);

    const mcpConfig = JSON.parse(
      await readFile(join(paths.hostDirectory, ".agents", "mcp_config.json"), "utf8"),
    );
    expect(mcpConfig).toEqual({
      mcpServers: {
        cyberdeck: {
          command: "/usr/local/bin/node",
          args: ["/opt/cyberdeck/dist/src/cli.js", "mcp", "--actor-session", SESSION_ID],
        },
      },
    });

    const rules = await readFile(join(paths.hostDirectory, ".agents", "rules", "AGENTS.md"), "utf8");
    expect(rules).toBe("You are a Cyberdeck orchestrator.\n");

    const sessionSettings = JSON.parse(await readFile(paths.settingsPath, "utf8"));
    expect(sessionSettings.permissions).toEqual({
      allow: [ANTIGRAVITY_CYBERDECK_MCP_PERMISSION],
      deny: ["write_file(*)", "command(*)"],
    });
    expect(sessionSettings.trustedWorkspaces.length).toBeGreaterThanOrEqual(2);
    expect((await stat(paths.settingsPath)).mode & 0o777).toBe(0o600);

    const hooks = JSON.parse(
      await readFile(join(paths.hostDirectory, ".agents", "hooks.json"), "utf8"),
    );
    expect(hooks.cyberdeck.SessionStart[0].command).toContain("--format antigravity --event SessionStart --bind-only");
    expect(hooks.cyberdeck.PreInvocation[0].command).toContain("--format antigravity --event PreInvocation");
    expect(hooks.cyberdeck.PreInvocation[0].command).not.toContain("--bind-only");

    await adapter.cleanupLaunch(record);
    await expect(stat(paths.settingsPath)).rejects.toThrow();
  });

  it("keeps --remote-control off and hooks --bind-only for workers, and omits MCP for ad-hoc sessions", async () => {
    const root = await makeTempDir("agy-worker-");
    const launchDir = join(root, "launch");
    const stateDir = join(root, "state");
    const settingsPath = join(root, "agy-settings.json");
    const workDir = join(root, "work");
    await mkdir(workDir, { recursive: true });

    const adapter = new AntigravityProviderAdapter({
      mcp: { nodePath: "/usr/local/bin/node", cliPath: "/opt/cyberdeck/dist/src/cli.js" },
      stateDirectory: stateDir,
      directory: launchDir,
      settingsPath,
      sourceEnvironment: { PATH: "/usr/bin:/bin", HOME: root },
    });

    const worker = sessionRecord({ cwd: workDir, kind: "worker", role: "worker", providerInstructions: undefined });
    const workerSpec = adapter.buildLaunchSpec(worker);
    expect(workerSpec.args).not.toContain("--remote-control");
    expect(workerSpec.args).toContain("--add-dir");
    await adapter.prepareLaunch(worker);
    const paths = antigravityMcpHostPaths(SESSION_ID, { directory: launchDir });
    const hooks = JSON.parse(
      await readFile(join(paths.hostDirectory, ".agents", "hooks.json"), "utf8"),
    );
    expect(hooks.cyberdeck.PreInvocation[0].command).toContain("--bind-only");
    expect(hooks.cyberdeck.Stop).toHaveLength(1);
    expect(hooks.cyberdeck.Stop[0].command).toContain("--bind-only");
    expect(hooks.cyberdeck.Stop[0].command).toContain("Stop");

    const editing = { ...worker, sandbox: "workspace-write" as const };
    const spec = adapter.buildLaunchSpec(editing, "edit the fixture");
    await adapter.prepareLaunch(editing);
    const args = spec.args;
    expect(args.filter(x => x === "--settings")).toHaveLength(1);
    expect(args[args.indexOf("--settings")+1]).toBe(paths.settingsPath);
    expect(args.filter(x => x === "--no-server")).toHaveLength(1);
    expect(args).toContain("--sandbox");
    expect(args[args.indexOf("--mode") + 1]).toBe("auto");
    expect(args).not.toContain("--remote-control");
    expect(JSON.parse(await readFile(paths.settingsPath, "utf8"))).toMatchObject({
      toolPermission: "strict", enableTerminalSandbox: true,
      allowNonWorkspaceAccess: false, permissions: { allow: [], ask: ["write_file(*)", "command(*)"] },
    });

    const adHoc = sessionRecord({ cwd: workDir, kind: undefined, role: undefined, providerInstructions: undefined });
    const adHocSpec = adapter.buildLaunchSpec(adHoc);
    expect(adHocSpec.args).not.toContain("--add-dir");
    expect(adHocSpec.args.filter(x => x === "--settings")).toHaveLength(1);
    expect(JSON.parse(adHocSpec.args[adHocSpec.args.indexOf("--settings")+1]!)).toMatchObject({
      permissions: { allow: [], deny: ["write_file(*)", "command(*)"] },
    });
    expect(adHocSpec.args).not.toContain("--remote-control");
  });

  it("captures conversation binding via notice hook entry, enables --conversation resume, and observes running model", async () => {
    const root = await makeTempDir("agy-resume-");
    const launchDir = join(root, "launch");
    const stateDir = join(root, "state");
    const workDir = join(root, "work");
    const transcriptPath = join(root, "transcript.jsonl");
    await mkdir(workDir, { recursive: true });
    await writeFile(transcriptPath, `${JSON.stringify({
      step_index: 1,
      source: "MODEL",
      type: "PLANNER_RESPONSE",
      status: "DONE",
      created_at: "2026-12-18T16:20:00Z",
      model: "gemini-4-carbon-high",
    })}\n`);

    const noticeDir = join(stateDir, "orchestrators", SESSION_ID);
    await mkdir(noticeDir, { recursive: true });
    await writeFile(join(noticeDir, "notice.json"), JSON.stringify({
      schemaVersion: 1,
      controllerId: "orchestrator:fleet",
      sessionId: SESSION_ID,
      cursor: 3,
      noticedCursor: 0,
      pending: 1,
      dropped: 0,
      text: "[cyberdeck notice] 1 worker settled; call cyberdeck_notifications_read",
      writtenAt: "2026-12-18T16:20:00.000Z",
    }));

    const adapter = new AntigravityProviderAdapter({
      mcp: { nodePath: "/usr/local/bin/node", cliPath: "/opt/cyberdeck/dist/src/cli.js" },
      stateDirectory: stateDir,
      directory: launchDir,
      sourceEnvironment: { PATH: "/usr/bin:/bin", HOME: root },
    });
    const record = sessionRecord({ cwd: workDir });

    // Unbound resume fails closed.
    expect(() => adapter.buildResumeSpec(record)).toThrow(/resume/iu);

    // PreInvocation hook records the binding AND returns Antigravity injectSteps protojson.
    const out: string[] = [];
    await runNoticeHookEntry({
      argv: [
        "--actor-session", SESSION_ID,
        "--state-directory", stateDir,
        "--format", "antigravity",
        "--event", "PreInvocation",
      ],
      stdin: async () => JSON.stringify({
        conversationId: "conv-agy-1234",
        transcriptPath,
        cwd: workDir,
      }),
      stdout: (text) => out.push(text),
      now: () => "2026-12-18T16:20:05.000Z",
    });

    expect(out).toHaveLength(1);
    expect(JSON.parse(out[0]!)).toEqual({
      injectSteps: [{
        systemMessage: {
          systemMessage: "[cyberdeck notice] 1 worker settled; call cyberdeck_notifications_read",
        },
      }],
    });

    const store = new AntigravityConversationBindingStore(stateDir);
    expect(await store.read(SESSION_ID)).toMatchObject({
      sessionId: SESSION_ID,
      nativeSessionId: "conv-agy-1234",
      transcriptPath,
      cwd: workDir,
    });

    // Bound resume emits --conversation conv-agy-1234.
    const resumeSpec = adapter.buildResumeSpec(record);
    expect(resumeSpec.args.slice(0, 2)).toEqual(["--conversation", "conv-agy-1234"]);
    expect(resumeSpec.args).toContain("--remote-control");

    // Cwd mismatch fails closed.
    expect(() => adapter.buildResumeSpec(sessionRecord({ cwd: "/different/cwd" }))).toThrow(/resume/iu);

    // Transcript store observes the live model from transcript.jsonl.
    const transcripts = new ThreadTranscriptStore(stateDir);
    await expect(transcripts.readObservedModel({
      sessionId: SESSION_ID,
      provider: "antigravity",
      cwd: workDir,
      createdAt: record.createdAt,
      turnNumber: 1,
    })).resolves.toEqual({
      model: "gemini-4-carbon-high",
      effort: "high",
      observedAt: "2026-12-18T16:20:00Z",
    });
  });
});
