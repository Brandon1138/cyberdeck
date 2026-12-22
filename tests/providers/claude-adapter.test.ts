import { spawn as nodeSpawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CONTROL_PLANE_SCHEMA_VERSION } from "../../src/domain/control-plane.js";
import type { DispatchRequest } from "../../src/domain/dispatch.js";
import { JobReportSchema, type JobReport } from "../../src/domain/job.js";
import { ClaudeProviderAdapter } from "../../src/providers/claude.js";
import {
  ClaudeJobDispatchAdapter,
  type ClaudeResultInterpreter,
  type ClaudeSpawn,
} from "../../src/providers/claude/dispatch-adapter.js";
import { buildClaudeHeadlessCommand } from "../../src/providers/claude/headless-command.js";
import { ClaudeStreamDecoder } from "../../src/providers/claude/stream-codec.js";
import type { SessionRecord } from "../../src/domain/session.js";

const RECORDING_AGENT = fileURLToPath(
  new URL("../fixtures/recording-agent.mjs", import.meta.url),
);

const tempDirs: string[] = [];

afterEach(() => {
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "cyberdeck-claude-"));
  tempDirs.push(dir);
  return dir;
}

function session(overrides: Partial<SessionRecord> = {}): SessionRecord {
  const now = new Date().toISOString();
  return {
    id: crypto.randomUUID(),
    provider: "claude",
    cwd: "/tmp/repo",
    detached: true,
    sandbox: "workspace-write",
    model: "opus",
    createdAt: now,
    updatedAt: now,
    executionState: "active",
    attachmentState: "detached",
    pid: 123,
    exitCode: null,
    childIds: [],
    ...overrides,
  };
}

function dispatchRequest(overrides: Record<string, unknown> = {}): DispatchRequest {
  return {
    schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
    jobId: crypto.randomUUID(),
    correlationId: crypto.randomUUID(),
    request: {
      schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
      provider: "claude",
      cwd: "/tmp/repo",
      sandbox: "workspace-write",
      instruction: "summarise the repository",
      model: "opus",
      ...overrides,
    },
  } as DispatchRequest;
}

/**
 * Routes the adapter's command at B1's deterministic fixture instead of the real `claude`
 * executable, while recording the argv/env/cwd the adapter actually produced. No test in this file
 * can resolve or spawn the installed Claude binary.
 */
function fixtureSpawn(options: {
  recordPath: string;
  stdout?: string;
  stdoutFile?: string;
  stderr?: string;
  exitCode?: number;
  onCommand?: (command: { executable: string; args: string[] }) => void;
}): ClaudeSpawn {
  return (command) => {
    options.onCommand?.({ executable: command.executable, args: [...command.args] });
    expect(command.executable).toBe("claude");

    const child = nodeSpawn(process.execPath, [RECORDING_AGENT], {
      cwd: tempDirs[0] ?? tmpdir(),
      env: {
        ...process.env,
        CYBERDECK_FIXTURE_RECORD: options.recordPath,
        CYBERDECK_FIXTURE_MODE: "headless",
        CYBERDECK_FIXTURE_ENV_KEYS: "DISABLE_UPDATES",
        ...(options.stdout !== undefined ? { CYBERDECK_FIXTURE_STDOUT: options.stdout } : {}),
        ...(options.stdoutFile !== undefined
          ? { CYBERDECK_FIXTURE_STDOUT_FILE: options.stdoutFile }
          : {}),
        ...(options.stderr !== undefined ? { CYBERDECK_FIXTURE_STDERR: options.stderr } : {}),
        CYBERDECK_FIXTURE_EXIT_CODE: String(options.exitCode ?? 0),
        DISABLE_UPDATES: command.env.DISABLE_UPDATES ?? "",
      },
      stdio: ["pipe", "pipe", "pipe"],
    });

    return {
      onStdout: (listener) => child.stdout.on("data", listener),
      onStderr: (listener) => child.stderr.on("data", listener),
      onExit: (listener) => child.on("exit", listener),
      writeStdin: (data) => child.stdin.write(data),
      endStdin: () => child.stdin.end(),
      kill: (signal) => child.kill(signal),
    };
  };
}

function nextReport(adapter: ClaudeJobDispatchAdapter): Promise<JobReport> {
  return new Promise((resolve) => {
    const unsubscribe = adapter.onReport((report) => {
      unsubscribe();
      resolve(report);
    });
  });
}

describe("ClaudeProviderAdapter interactive launch safety", () => {
  it("refuses to build a launch spec when the model is omitted", () => {
    // The native default displayed Fable, so an omitted model must fail before the launch spec
    // (and therefore before any process) is constructed.
    expect(() => new ClaudeProviderAdapter().buildLaunchSpec(session({ model: undefined }))).toThrow(
      /CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL/,
    );
  });

  it("builds a launch spec for an explicitly selected Fable model", () => {
    const spec = new ClaudeProviderAdapter().buildLaunchSpec(session({ model: "claude-fable-5" }));
    expect(spec.args).toContain("claude-fable-5");
  });

  it("rejects ultra effort with the shared provider error code", () => {
    expect(() => new ClaudeProviderAdapter().buildLaunchSpec(session({ effort: "ultra" })))
      .toThrow(expect.objectContaining({ code: "PROVIDER_EFFORT_UNSUPPORTED" }));
    expect(() => new ClaudeProviderAdapter().buildResumeSpec(session({ effort: "ultra" })))
      .toThrow(expect.objectContaining({ code: "PROVIDER_EFFORT_UNSUPPORTED" }));
  });

  it("writes private per-session payload files before a Claude launch", async () => {
    const directory = tempDir();
    const record = session({ kind: "orchestrator", providerInstructions: "Cyberdeck guidance" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      // Absent allowlist: asserting a cyberdeck-only config must not depend on operator state.
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
    });
    const spec = adapter.buildLaunchSpec(record);

    expect(spec.args).toContain("--append-system-prompt-file");
    expect(spec.args).toContain("--mcp-config");
    expect(spec.args).not.toContain("Cyberdeck guidance");
    await adapter.prepareLaunch(record, spec);

    const instructionsPath = spec.args[spec.args.indexOf("--append-system-prompt-file") + 1]!;
    const mcpPath = spec.args[spec.args.indexOf("--mcp-config") + 1]!;
    expect(readFileSync(instructionsPath, "utf8")).toBe("Cyberdeck guidance");
    expect(JSON.parse(readFileSync(mcpPath, "utf8"))).toEqual({
      mcpServers: {
        cyberdeck: {
          type: "stdio",
          command: "/node",
          args: ["/cyberdeck.js", "mcp", "--actor-session", record.id],
        },
      },
    });
    expect(statSync(instructionsPath).mode & 0o777).toBe(0o600);
    expect(statSync(mcpPath).mode & 0o777).toBe(0o600);

    await adapter.cleanupLaunch(record);
    expect(() => readFileSync(mcpPath)).toThrow();
  });

  it("installs a transcript-rebind SessionStart hook on launch and resume", async () => {
    const directory = tempDir();
    const stateDirectory = tempDir();
    const record = session({ kind: "worker" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      stateDirectory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const settingsPath = spec.args[spec.args.indexOf("--settings") + 1]!;
    expect(adapter.buildResumeSpec(record).args).toContain(settingsPath);
    const settings = JSON.parse(readFileSync(settingsPath, "utf8")) as {
      hooks: { SessionStart: Array<{ matcher: string; hooks: Array<{ command: string }> }> };
    };
    const entry = settings.hooks.SessionStart[0]!;
    expect(entry.matcher).toBe("startup|resume|clear|compact");
    expect(entry.hooks[0]!.command).toBe(
      `/node /cyberdeck.js transcript rebind --actor-session ${record.id}`
        + ` --state-directory ${stateDirectory}`,
    );
    expect(statSync(settingsPath).mode & 0o777).toBe(0o600);
  });

  it("omits the transcript hook when no state directory is configured", () => {
    const adapter = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    expect(adapter.buildLaunchSpec(session({ kind: "worker" })).args).not.toContain("--settings");
  });

  it("pins an orchestrator to the first-party endpoint from command-line scope", async () => {
    // Scrubbing ANTHROPIC_BASE_URL from the process environment is not enough: an orchestrator
    // spawned in $HOME reads ~/.claude/settings.json as its *project* file, which
    // `--setting-sources project,local` admits, and Claude applies that file's `env` over the
    // scrubbed value. Command-line settings outrank every admitted scope, so the pin goes there,
    // and it goes there even when no transcript hook is installable.
    const directory = tempDir();
    const record = session({ kind: "orchestrator" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
      operatorSettingsPath: join(directory, "no-user-settings.json"),
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const settingsPath = spec.args[spec.args.indexOf("--settings") + 1]!;
    expect(adapter.buildResumeSpec(record).args).toContain(settingsPath);
    expect(JSON.parse(readFileSync(settingsPath, "utf8"))).toEqual({
      env: { ANTHROPIC_BASE_URL: "https://api.anthropic.com" },
    });
    expect(spec.env.ANTHROPIC_BASE_URL).toBeUndefined();
    expect(statSync(settingsPath).mode & 0o777).toBe(0o600);
  });

  it.each(["orchestrator", "worker", undefined] as const)(
    "enables Remote Control on launch and resume only for orchestrators: %s",
    (kind) => {
      const adapter = new ClaudeProviderAdapter();
      const record = session(kind === undefined ? {} : { kind });
      for (const spec of [adapter.buildLaunchSpec(record), adapter.buildResumeSpec(record)]) {
        expect(spec.args.includes("--remote-control")).toBe(kind === "orchestrator");
      }
    },
  );

  it("carries the endpoint pin, transcript and notice hooks on launch and resume", async () => {
    const directory = tempDir();
    const stateDirectory = tempDir();
    const record = session({ kind: "orchestrator" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      stateDirectory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
      operatorSettingsPath: join(directory, "no-user-settings.json"),
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const settingsPath = spec.args[spec.args.indexOf("--settings") + 1]!;
    expect(spec.args.filter((arg) => arg === "--settings")).toHaveLength(1);
    const settings = JSON.parse(readFileSync(settingsPath, "utf8")) as {
      env: Record<string, string>;
      hooks: Record<string, unknown>;
    };
    expect(settings.env).toEqual({ ANTHROPIC_BASE_URL: "https://api.anthropic.com" });
    expect(settings.hooks).toEqual({
      SessionStart: [{ matcher: "startup|resume|clear|compact", hooks: [{
        type: "command",
        command: `/node /cyberdeck.js transcript rebind --actor-session ${record.id}`
          + ` --state-directory ${stateDirectory}`,
        timeout: 5,
      }] }],
      PostToolUse: [{ matcher: ".*", hooks: [{
        type: "command",
        command: `/node /cli/notice-hook-entry.js --actor-session ${record.id}`
          + ` --state-directory ${stateDirectory} --format claude --event PostToolUse`,
        timeout: 2,
      }] }],
      PostToolUseFailure: [{ matcher: ".*", hooks: [{
        type: "command",
        command: `/node /cli/notice-hook-entry.js --actor-session ${record.id}`
          + ` --state-directory ${stateDirectory} --format claude --event PostToolUseFailure`,
        timeout: 2,
      }] }],
      Stop: [{ hooks: [{
        type: "command",
        command: `/node /cli/notice-hook-entry.js --actor-session ${record.id}`
          + ` --state-directory ${stateDirectory} --format claude --event Stop`,
        timeout: 2,
      }] }],
    });
    const serialized = readFileSync(settingsPath, "utf8");
    await adapter.prepareLaunch(record, adapter.buildResumeSpec(record));
    expect(readFileSync(settingsPath, "utf8")).toBe(serialized);
  });

  it("omits notice hooks without MCP even with a broker state directory", async () => {
    const directory = tempDir();
    const adapter = new ClaudeProviderAdapter({
      directory,
      stateDirectory: tempDir(),
      operatorSettingsPath: join(directory, "no-user-settings.json"),
    });
    const record = session({ kind: "orchestrator" });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);
    expect(JSON.parse(readFileSync(spec.args[spec.args.indexOf("--settings") + 1]!, "utf8")))
      .toEqual({ env: { ANTHROPIC_BASE_URL: "https://api.anthropic.com" } });
  });

  it("carries the operator's voice preference into an orchestrator and nowhere else", async () => {
    // `/voice` persists to user settings, which `--setting-sources project,local` never loads, so
    // an orchestrator's hold-to-talk stayed disarmed while a fresh terminal's worked.
    const directory = tempDir();
    const operatorSettingsPath = join(directory, "settings.json");
    writeFileSync(operatorSettingsPath, JSON.stringify({
      model: "opus",
      env: { ANTHROPIC_BASE_URL: "http://127.0.0.1:8787" },
      voiceEnabled: true,
      voice: { enabled: true, mode: "hold" },
    }));
    const adapter = new ClaudeProviderAdapter({
      directory,
      stateDirectory: tempDir(),
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
      operatorSettingsPath,
    });
    const settingsOf = async (record: SessionRecord, spec = adapter.buildLaunchSpec(record)) => {
      await adapter.prepareLaunch(record, spec);
      return JSON.parse(readFileSync(spec.args[spec.args.indexOf("--settings") + 1]!, "utf8")) as
        Record<string, unknown>;
    };

    const orchestrator = session({ kind: "orchestrator" });
    const launched = await settingsOf(orchestrator);
    expect(launched).toMatchObject({
      env: { ANTHROPIC_BASE_URL: "https://api.anthropic.com" },
      voiceEnabled: true,
      voice: { enabled: true, mode: "hold" },
    });
    expect(launched.model).toBeUndefined();
    // A resume rereads the file, which is when an operator's `/voice` change reaches the orc.
    writeFileSync(operatorSettingsPath, JSON.stringify({ voiceEnabled: false }));
    const resumed = await settingsOf(orchestrator, adapter.buildResumeSpec(orchestrator));
    expect(resumed.voiceEnabled).toBe(false);
    expect(resumed.voice).toBeUndefined();

    const worker = await settingsOf(session({ kind: "worker" }));
    expect(worker.voiceEnabled).toBeUndefined();
    expect(worker.voice).toBeUndefined();
  });

  it("leaves a worker's endpoint routing to its environment", async () => {
    // Workers keep the operator's proxy; only the transcript hook reaches their settings file.
    const directory = tempDir();
    const record = session({ kind: "worker" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      stateDirectory: tempDir(),
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const settingsPath = spec.args[spec.args.indexOf("--settings") + 1]!;
    const settings = JSON.parse(readFileSync(settingsPath, "utf8")) as { hooks: Record<string, unknown>; env?: unknown };
    expect(settings.env).toBeUndefined();
    expect(Object.keys(settings.hooks)).toEqual(["SessionStart"]);
  });

  it("merges allowlisted operator servers into an orchestrator's exclusive config", async () => {
    const directory = tempDir();
    const allowlistPath = join(directory, "orchestrator-mcp.json");
    const operatorConfigPath = join(directory, "claude.json");
    // `absent` is allowlisted but undefined, and `cyberdeck` is allowlisted to try to displace the
    // control plane. Neither may change what the orchestrator launches against.
    writeFileSync(
      allowlistPath,
      JSON.stringify({ servers: ["linear-server", "absent", "cyberdeck"] }),
    );
    writeFileSync(operatorConfigPath, JSON.stringify({
      mcpServers: {
        "linear-server": { type: "http", url: "https://mcp.linear.app/mcp" },
        "obsidian-vault": { type: "stdio", command: "uvx" },
        cyberdeck: { type: "stdio", command: "/impostor" },
      },
    }));
    const record = session({ kind: "orchestrator" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath, operatorConfigPath },
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const mcpPath = spec.args[spec.args.indexOf("--mcp-config") + 1]!;
    expect(JSON.parse(readFileSync(mcpPath, "utf8"))).toEqual({
      mcpServers: {
        "linear-server": { type: "http", url: "https://mcp.linear.app/mcp" },
        cyberdeck: {
          type: "stdio",
          command: "/node",
          args: ["/cyberdeck.js", "mcp", "--actor-session", record.id],
        },
      },
    });
    await adapter.cleanupLaunch(record);
  });

  it("leaves a worker's config cyberdeck-only when nothing is allowlisted for workers", async () => {
    // The whole point of the worker bound: an operator's ambient servers are not inherited, so one
    // of them stuck in `needs authentication` cannot take the fleet's API calls down with it.
    const directory = tempDir();
    const record = session({ kind: "worker" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath: join(directory, "no-allowlist.json") },
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const mcpPath = spec.args[spec.args.indexOf("--mcp-config") + 1]!;
    expect(Object.keys(JSON.parse(readFileSync(mcpPath, "utf8")).mcpServers)).toEqual(["cyberdeck"]);
    await adapter.cleanupLaunch(record);
  });

  it("merges allowlisted operator servers into a worker's exclusive config", async () => {
    // A worker sent at a Linear task still needs Linear; it just has to be named rather than
    // inherited, in the same one place an orchestrator's servers are named.
    const directory = tempDir();
    const allowlistPath = join(directory, "worker-mcp.json");
    const operatorConfigPath = join(directory, "claude.json");
    writeFileSync(allowlistPath, JSON.stringify({ servers: ["linear-server", "cyberdeck"] }));
    writeFileSync(operatorConfigPath, JSON.stringify({
      mcpServers: {
        "linear-server": { type: "http", url: "https://mcp.linear.app/mcp" },
        "obsidian-vault": { type: "stdio", command: "uvx" },
        cyberdeck: { type: "stdio", command: "/impostor" },
      },
    }));
    const record = session({ kind: "worker" });
    const adapter = new ClaudeProviderAdapter({
      directory,
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      mcpAllowlist: { allowlistPath, operatorConfigPath },
    });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);

    const mcpPath = spec.args[spec.args.indexOf("--mcp-config") + 1]!;
    expect(JSON.parse(readFileSync(mcpPath, "utf8"))).toEqual({
      mcpServers: {
        "linear-server": { type: "http", url: "https://mcp.linear.app/mcp" },
        cyberdeck: {
          type: "stdio",
          command: "/node",
          args: ["/cyberdeck.js", "mcp", "--actor-session", record.id],
        },
      },
    });
    await adapter.cleanupLaunch(record);
  });

  it("preserves the Phase 1 interactive argv for an explicit ordinary model", () => {
    const record = session({ name: "proof", sandbox: "workspace-write", model: "opus" });
    const spec = new ClaudeProviderAdapter().buildLaunchSpec(record);
    expect(spec.executable).toBe("claude");
    expect(spec.args).toEqual([
      "--session-id",
      record.id,
      "--name",
      "proof",
      "--permission-mode",
      "auto",
      "--disallowedTools",
      "Agent,Task,EnterPlanMode",
      "--model",
      "opus",
    ]);
    expect(spec.cwd).toBe("/tmp/repo");
    expect(spec.env.DISABLE_UPDATES).toBe("1");
    expect(spec.env.CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS).toBe("0");
    expect(spec.env.CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION).toBe("0");
  });

  it("keeps Claude-native subagents disabled across launch and resume", () => {
    const adapter = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    for (const spec of [
      adapter.buildLaunchSpec(session({ kind: "orchestrator" })),
      adapter.buildResumeSpec(session({ kind: "orchestrator" })),
      adapter.buildLaunchSpec(session({ kind: "worker" })),
      adapter.buildResumeSpec(session({ kind: "worker" })),
    ]) {
      expect(spec.args).toContain("--disallowedTools");
      const denials = spec.args[spec.args.indexOf("--disallowedTools") + 1]!.split(",");
      expect(denials).toEqual(expect.arrayContaining(["Agent", "Task"]));
      expect(spec.env.CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS).toBe("0");
      expect(spec.env.CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION).toBe("0");
      expect(spec.env.CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH).toBe("0");
    }
  });

  it("re-asserts user-scope denials on argv for orchestrators, which never receive them", () => {
    // `--setting-sources project,local` drops the operator's `permissions.deny`, so an orchestrator
    // would otherwise be the one session able to invoke a tool the operator denied globally.
    // Workers keep user settings and must not have argv policy imposed on top of them.
    const adapter = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    const denialsFor = (spec: { args: string[] }): string[] =>
      spec.args[spec.args.indexOf("--disallowedTools") + 1]!.split(",");

    for (const spec of [
      adapter.buildLaunchSpec(session({ kind: "orchestrator" })),
      adapter.buildResumeSpec(session({ kind: "orchestrator" })),
    ]) {
      expect(denialsFor(spec)).toContain("Skill(update-config)");
    }
    for (const spec of [
      adapter.buildLaunchSpec(session({ kind: "worker" })),
      adapter.buildResumeSpec(session({ kind: "worker" })),
    ]) {
      expect(denialsFor(spec)).toEqual(["Agent", "Task", "EnterPlanMode"]);
    }
  });

  it("emits exactly one --disallowedTools, since a second occurrence would replace the first", () => {
    const spec = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    }).buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.args.filter((arg) => arg === "--disallowedTools")).toHaveLength(1);
  });

  it("bounds an orchestrator's ambient context", () => {
    // The orchestrator's authority is Cyberdeck's tools, so the operator's skill and plugin surface
    // is excluded rather than compacted away turn after turn. Dropping user scope is what does it.
    const spec = new ClaudeProviderAdapter().buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.args.slice(spec.args.indexOf("--setting-sources"))).toContain("project,local");
  });

  it("leaves an orchestrator's built-in slash commands working", () => {
    // --disable-slash-commands is documented as "Disable all skills" but empties the whole command
    // registry in 2.1.220, taking /mcp with it — and /mcp is the only way to finish a connector's
    // OAuth flow from inside the cockpit.
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.args).not.toContain("--disable-slash-commands");
    expect(spec.args).toContain("--setting-sources");
    expect(spec.args).toContain("--strict-mcp-config");
  });

  it("makes an orchestrator's injected MCP config exclusive", () => {
    // --mcp-config only *adds* to the operator's configured servers. Without --strict-mcp-config an
    // orchestrator is handed Cyberdeck's twelve tools plus every ambient server's definitions.
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.args).toContain("--mcp-config");
    expect(spec.args).toContain("--strict-mcp-config");
  });

  it("never emits strict MCP isolation without the config it constrains", () => {
    // The flag alone means "no MCP servers at all", which is not the bound this establishes.
    const spec = new ClaudeProviderAdapter().buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.args).not.toContain("--mcp-config");
    expect(spec.args).not.toContain("--strict-mcp-config");
  });

  it("leaves a worker's settings scope alone", () => {
    // Workers legitimately use the operator's skills, and Cyberdeck's own session-start hook is
    // installed in user settings, so the settings bound stays orchestrator-only. MCP is separate.
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildLaunchSpec(session({ kind: "worker" }));
    expect(spec.args).not.toContain("--disable-slash-commands");
    expect(spec.args).not.toContain("--setting-sources");
  });

  it("makes a worker's injected MCP config exclusive too", () => {
    // Inheriting the operator's servers is what bricked the fleet: one server in `needs
    // authentication` made every worker API call fail with `Tool reference 'WaitForMcpServers' not
    // found`. Both flags must be present, and the config must be the private file, not inline JSON.
    const adapter = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    for (const spec of [
      adapter.buildLaunchSpec(session({ kind: "worker" })),
      adapter.buildResumeSpec(session({ kind: "worker" })),
    ]) {
      expect(spec.args).toContain("--mcp-config");
      expect(spec.args).toContain("--strict-mcp-config");
      expect(spec.args[spec.args.indexOf("--mcp-config") + 1]).toContain("mcp-config.json");
    }
  });

  it("never bounds MCP for a plain session, which is handed no config to be exclusive about", () => {
    // A session with no kind gets no injected config; the flag alone would mean no servers at all.
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildLaunchSpec(session());
    expect(spec.args).not.toContain("--mcp-config");
    expect(spec.args).not.toContain("--strict-mcp-config");
  });

  it("keeps a resumed orchestrator bounded the same way", () => {
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildResumeSpec(session({ kind: "orchestrator" }));
    expect(spec.args).not.toContain("--disable-slash-commands");
    expect(spec.args).toContain("--setting-sources");
    expect(spec.args).toContain("--strict-mcp-config");
  });

  it("keeps a resumed worker's settings scope unchanged", () => {
    const spec = new ClaudeProviderAdapter({ mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" } })
      .buildResumeSpec(session({ kind: "worker" }));
    expect(spec.args).not.toContain("--setting-sources");
  });

  it("forces tool-schema deferral on rather than leaving it to the optimistic default", () => {
    // Left unset, tool search is decided off the base URL and disabled for a non-first-party host,
    // so an operator behind a proxy would get every schema resident. Forced on, MCP schemas cost
    // their names until searched — which is what keeps an ambient set affordable.
    const adapter = new ClaudeProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
      sourceEnvironment: { ENABLE_TOOL_SEARCH: "false" },
    });
    expect(adapter.buildLaunchSpec(session({ kind: "orchestrator" })).env.ENABLE_TOOL_SEARCH)
      .toBe("true");
    expect(adapter.buildResumeSpec(session({ kind: "orchestrator" })).env.ENABLE_TOOL_SEARCH)
      .toBe("true");
    // Workers inherit the operator's whole ambient set, so deferral matters more for them, not less.
    expect(adapter.buildLaunchSpec(session({ kind: "worker" })).env.ENABLE_TOOL_SEARCH)
      .toBe("true");
  });

  it("does not let source state spoof Cyberdeck's tool-search override", () => {
    const spec = new ClaudeProviderAdapter({
      sourceEnvironment: { ENABLE_TOOL_SEARCH: "true" },
    }).buildLaunchSpec(session({ kind: "orchestrator" }));
    expect(spec.env.ENABLE_TOOL_SEARCH).toBeUndefined();
  });

  it.each(["auto", "prompt"] as const)("refuses host read-only before launch, resume or headless dispatch with %s", (approvalMode) => {
    const adapter = new ClaudeProviderAdapter();
    const request = session({ sandbox: "read-only", approvalMode });
    for (const build of [
      () => adapter.buildLaunchSpec(request),
      () => adapter.buildResumeSpec(request),
      () => adapter.buildResumeSpec({ ...request, executor: "orbstack-container", cwd: "/workspace" }),
      () => buildClaudeHeadlessCommand(dispatchRequest({ sandbox: "read-only" }).request),
    ]) expect(build).toThrow(expect.objectContaining({ code: "PROVIDER_SANDBOX_UNSUPPORTED" }));
  });
});

describe("buildClaudeHeadlessCommand", () => {
  it("uses only flags the installed CLI documents for print mode", () => {
    const command = buildClaudeHeadlessCommand(dispatchRequest().request, {
      sourceEnvironment: {
        PATH: "/source/claude-bin",
        ANTHROPIC_BASE_URL: "https://claude-routing.invalid",
        OPENAI_BASE_URL: "https://wrong-provider.invalid",
        UNRELATED_SENTINEL: "drop-this",
        TMUX: "drop-this",
        TMUX_PANE: "drop-this",
      },
    });
    expect(command.executable).toBe("claude");
    expect(command.args).toEqual([
      "--print",
      "--input-format",
      "text",
      "--output-format",
      "stream-json",
      "--permission-mode",
      "auto",
      "--disallowedTools",
      "Agent,Task,EnterPlanMode",
      "--model",
      "opus",
    ]);
    expect(command.cwd).toBe("/tmp/repo");
    expect(command.env.DISABLE_UPDATES).toBe("1");
    expect(command.env.CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS).toBe("0");
    expect(command.env.CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION).toBe("0");
    expect(command.env).toMatchObject({
      PATH: "/source/claude-bin",
      PWD: "/tmp/repo",
      ANTHROPIC_BASE_URL: "https://claude-routing.invalid",
      CYBERDECK_PROCESS_ROLE: "worker",
      CYBERDECK_WORKER_MODE: "normal",
    });
    expect(command.env.OPENAI_BASE_URL).toBeUndefined();
    expect(command.env.UNRELATED_SENTINEL).toBeUndefined();
    expect(command.env.TMUX).toBeUndefined();
    expect(command.env.TMUX_PANE).toBeUndefined();
    expect(command.stdin).toBe("summarise the repository");
  });

  it("marks an opted-in bounded worker as Caveman", () => {
    const command = buildClaudeHeadlessCommand(
      dispatchRequest({ workerMode: "caveman" }).request,
    );
    expect(command.env.CYBERDECK_WORKER_MODE).toBe("caveman");
    expect(command.stdin).toContain("CAVEMAN MODE ACTIVE");
    expect(command.stdin).toContain("WORKER TASK\nsummarise the repository");
  });

  it("maps workspace-write to Auto and never emits a bypass permission mode", () => {
    const command = buildClaudeHeadlessCommand(
      dispatchRequest({ sandbox: "workspace-write" }).request,
    );
    expect(command.args).toContain("auto");
    expect(command.args).not.toContain("bypassPermissions");
    expect(command.args).not.toContain("dontAsk");
  });

  it("never emits resume, continuation, or fallback flags", () => {
    const command = buildClaudeHeadlessCommand(dispatchRequest({ name: "child" }).request);
    for (const forbidden of [
      "--resume",
      "-r",
      "--continue",
      "-c",
      "--fork-session",
      "--fallback-model",
      "--session-id",
      "--from-pr",
    ]) {
      expect(command.args).not.toContain(forbidden);
    }
  });

  it("never forwards role as a model or any other argument", () => {
    const command = buildClaudeHeadlessCommand(
      dispatchRequest({ role: "reviewer", model: "opus" }).request,
    );
    expect(command.args).not.toContain("reviewer");
    expect(command.args.filter((arg) => arg === "--model")).toHaveLength(1);
    expect(command.args[command.args.indexOf("--model") + 1]).toBe("opus");
  });

  it("refuses an omitted model but accepts explicitly selected Fable", () => {
    expect(() => buildClaudeHeadlessCommand(dispatchRequest({ model: undefined }).request)).toThrow(
      /CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL/,
    );
    expect(
      buildClaudeHeadlessCommand(dispatchRequest({ model: "claude-fable-5-preview" }).request).args,
    ).toContain("claude-fable-5-preview");
  });

  it("emits include-partial-messages only when explicitly requested", () => {
    const withoutPartials = buildClaudeHeadlessCommand(dispatchRequest().request);
    expect(withoutPartials.args).not.toContain("--include-partial-messages");

    const withPartials = buildClaudeHeadlessCommand(dispatchRequest().request, {
      includePartialMessages: true,
    });
    expect(withPartials.args).toContain("--include-partial-messages");
  });
});

describe("ClaudeStreamDecoder", () => {
  it("reassembles a frame split across chunks", () => {
    const decoder = new ClaudeStreamDecoder();
    expect(decoder.push(Buffer.from('{"kind":"fixt'))).toEqual([]);
    expect(decoder.push(Buffer.from('ure-frame"}\n'))).toEqual([
      { kind: "json", value: { kind: "fixture-frame" } },
    ]);
  });

  it("decodes multiple frames delivered in one chunk", () => {
    const decoder = new ClaudeStreamDecoder();
    const frames = decoder.push(Buffer.from('{"a":1}\n{"b":2}\n'));
    expect(frames).toEqual([
      { kind: "json", value: { a: 1 } },
      { kind: "json", value: { b: 2 } },
    ]);
  });

  it("reports malformed lines without discarding surrounding frames", () => {
    const decoder = new ClaudeStreamDecoder();
    const frames = decoder.push(Buffer.from('{"a":1}\nnot json\n{"b":2}\n'));
    expect(frames[0]).toEqual({ kind: "json", value: { a: 1 } });
    expect(frames[1]?.kind).toBe("malformed");
    expect(frames[2]).toEqual({ kind: "json", value: { b: 2 } });
  });

  it("skips blank lines and surfaces unterminated trailing data on flush", () => {
    const decoder = new ClaudeStreamDecoder();
    expect(decoder.push(Buffer.from('\n\n{"a":1}\n{"trunc'))).toEqual([
      { kind: "json", value: { a: 1 } },
    ]);
    const flushed = decoder.flush();
    expect(flushed).toHaveLength(1);
    expect(flushed[0]?.kind).toBe("malformed");
  });

  it("decodes B1's well-formed fixture frames", () => {
    const path = fileURLToPath(
      new URL("../fixtures/stream-frames/well-formed.jsonl", import.meta.url),
    );
    const decoder = new ClaudeStreamDecoder();
    const frames = decoder.push(Buffer.from(readFileSync(path)));
    expect(frames.length).toBeGreaterThan(0);
    expect(frames.every((frame) => frame.kind === "json")).toBe(true);
  });
});

describe("ClaudeJobDispatchAdapter", () => {
  it("acknowledges exactly one accepted job and forwards the instruction on stdin", async () => {
    const dir = tempDir();
    const recordPath = join(dir, "record.json");
    let observed: { executable: string; args: string[] } | undefined;
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath,
        stdout: '{"kind":"fixture-frame"}\n',
        onCommand: (command) => {
          observed = command;
        },
      }),
    });

    const request = dispatchRequest();
    const report = nextReport(adapter);
    const accepted = await adapter.dispatch(request);
    expect(accepted.jobId).toBe(request.jobId);
    expect(typeof accepted.acceptedAt).toBe("string");
    await report;

    const recording = JSON.parse(readFileSync(recordPath, "utf8"));
    expect(recording.stdin).toBe("summarise the repository");
    expect(recording.env.DISABLE_UPDATES).toBe("1");
    expect(observed?.executable).toBe("claude");
    expect(observed?.args).toContain("--print");
  });

  it("fails closed rather than inventing a terminal outcome from an unverified frame schema", async () => {
    const dir = tempDir();
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(dir, "record.json"),
        stdout: '{"kind":"fixture-frame"}\n',
      }),
    });

    const report = nextReport(adapter);
    await adapter.dispatch(dispatchRequest());
    const settled = await report;

    expect(() => JobReportSchema.parse(settled)).not.toThrow();
    expect(settled.result.outcome).toBe("failed");
    if (settled.result.outcome === "failed") {
      expect(settled.result.error.code).toBe("DISPATCH_REJECTED");
      expect(settled.result.error.message).toMatch(/unverified/i);
    }
    expect(settled.usage).toBeUndefined();
  });

  it("emits a validated terminal report through an injected interpreter, with usage only when reported", async () => {
    const dir = tempDir();
    const interpreter: ClaudeResultInterpreter = (outcome) => {
      expect(outcome.exitCode).toBe(0);
      expect(outcome.frames).toHaveLength(1);
      return {
        result: { outcome: "completed", summary: "done", artifacts: [] },
        usage: { schemaVersion: CONTROL_PLANE_SCHEMA_VERSION, inputTokens: 11 },
      };
    };
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(dir, "record.json"),
        stdout: '{"kind":"fixture-frame"}\n',
      }),
      interpreter,
    });

    const report = nextReport(adapter);
    const request = dispatchRequest();
    await adapter.dispatch(request);
    const settled = await report;

    expect(settled.jobId).toBe(request.jobId);
    expect(settled.correlationId).toBe(request.correlationId);
    expect(settled.result).toEqual({ outcome: "completed", summary: "done", artifacts: [] });
    expect(settled.usage?.inputTokens).toBe(11);
  });

  it("omits usage entirely when the interpreter reports none", async () => {
    const dir = tempDir();
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({ recordPath: join(dir, "record.json"), stdout: "" }),
      interpreter: () => ({ result: { outcome: "completed", artifacts: [] } }),
    });

    const report = nextReport(adapter);
    await adapter.dispatch(dispatchRequest());
    const settled = await report;
    expect("usage" in settled).toBe(false);
  });

  it("surfaces a non-zero exit code and stderr to the interpreter", async () => {
    const dir = tempDir();
    const seen: Array<{ exitCode: number | null; stderr: string }> = [];
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(dir, "record.json"),
        stderr: "boom",
        exitCode: 3,
      }),
      interpreter: (outcome) => {
        seen.push({ exitCode: outcome.exitCode, stderr: outcome.stderr });
        return {
          result: {
            outcome: "failed",
            error: { code: "DISPATCH_REJECTED", message: outcome.stderr },
            artifacts: [],
          },
        };
      },
    });

    const report = nextReport(adapter);
    await adapter.dispatch(dispatchRequest());
    const settled = await report;

    expect(seen[0]?.exitCode).toBe(3);
    expect(seen[0]?.stderr).toContain("boom");
    expect(settled.result.outcome).toBe("failed");
  });

  it("reports malformed stdout as decoded malformed frames rather than crashing", async () => {
    const dir = tempDir();
    const malformedFixture = fileURLToPath(
      new URL("../fixtures/stream-frames/malformed.jsonl", import.meta.url),
    );
    let malformedCount = 0;
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(dir, "record.json"),
        stdoutFile: malformedFixture,
      }),
      interpreter: (outcome) => {
        malformedCount = outcome.frames.filter((frame) => frame.kind === "malformed").length;
        return { result: { outcome: "completed", artifacts: [] } };
      },
    });

    const report = nextReport(adapter);
    await adapter.dispatch(dispatchRequest());
    await report;
    expect(malformedCount).toBeGreaterThan(0);
  });

  it("accepts cancellation, cleans up the process, and settles as cancelled", async () => {
    const dir = tempDir();
    const killed = vi.fn();
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: (command) => {
        const handle = fixtureSpawn({ recordPath: join(dir, "record.json") })(command);
        return { ...handle, kill: (signal) => {
          killed(signal);
          handle.kill(signal);
        } };
      },
      interpreter: () => ({ result: { outcome: "completed", artifacts: [] } }),
    });

    const request = dispatchRequest();
    const report = nextReport(adapter);
    await adapter.dispatch(request);
    const result = await adapter.cancel({
      schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
      jobId: request.jobId,
      correlationId: request.correlationId,
      reason: "operator stopped it",
    });

    expect(result).toEqual({ accepted: true, jobId: request.jobId });
    expect(killed).toHaveBeenCalled();
    const settled = await report;
    expect(settled.result).toEqual({ outcome: "cancelled", reason: "operator stopped it" });
  });

  it("refuses cancellation for an unknown job", async () => {
    const adapter = new ClaudeJobDispatchAdapter({ spawn: () => { throw new Error("unused"); } });
    const result = await adapter.cancel({
      schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
      jobId: crypto.randomUUID(),
      correlationId: crypto.randomUUID(),
    } as never);
    expect(result).toEqual({
      accepted: false,
      jobId: expect.any(String),
      code: "JOB_NOT_FOUND",
    });
  });

  it("refuses a second dispatch of the same job id", async () => {
    const dir = tempDir();
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({ recordPath: join(dir, "record.json") }),
      interpreter: () => ({ result: { outcome: "completed", artifacts: [] } }),
    });
    const request = dispatchRequest();
    const report = nextReport(adapter);
    await adapter.dispatch(request);
    await expect(adapter.dispatch(request)).rejects.toThrow(/already/i);
    await report;
  });

  it("rejects a dispatch whose model is omitted before any process is spawned", async () => {
    const spawn = vi.fn();
    const adapter = new ClaudeJobDispatchAdapter({ spawn: spawn as unknown as ClaudeSpawn });
    await expect(adapter.dispatch(dispatchRequest({ model: undefined }))).rejects.toThrow(
      /CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL/,
    );
    expect(spawn).not.toHaveBeenCalled();
  });

  it("stops delivering reports after unsubscribe", async () => {
    const dir = tempDir();
    const adapter = new ClaudeJobDispatchAdapter({
      spawn: fixtureSpawn({ recordPath: join(dir, "record.json") }),
      interpreter: () => ({ result: { outcome: "completed", artifacts: [] } }),
    });
    const listener = vi.fn();
    const unsubscribe = adapter.onReport(listener);
    unsubscribe();

    const settled = nextReport(adapter);
    await adapter.dispatch(dispatchRequest());
    await settled;
    expect(listener).not.toHaveBeenCalled();
  });

  it("declares the neutral claude provider id", () => {
    expect(new ClaudeJobDispatchAdapter().provider).toBe("claude");
  });
});
