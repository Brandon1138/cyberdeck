import { spawn as nodeSpawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it, vi } from "vitest";
import { JobControlPlane } from "../../src/control-plane/job-control-plane.js";
import { InMemoryProviderRegistry } from "../../src/control-plane/provider-registry.js";
import { CONTROL_PLANE_SCHEMA_VERSION } from "../../src/domain/control-plane.js";
import type { DispatchRequest } from "../../src/domain/dispatch.js";
import type { JobReport } from "../../src/domain/job.js";
import {
  CURSOR_PROVIDER_DESCRIPTOR,
  CursorJobDispatchAdapter,
  type CursorProcessHandle,
  type CursorResultInterpreter,
  type CursorSpawn,
} from "../../src/providers/cursor/dispatch-adapter.js";
import {
  buildCursorHeadlessCommand,
  buildCursorInteractiveCommand,
  buildCursorScoutCommand,
} from "../../src/providers/cursor/commands.js";
import { CursorStreamDecoder } from "../../src/providers/cursor/stream-codec.js";
import { CursorProviderAdapter } from "../../src/providers/cursor/session-adapter.js";
import {
  CURSOR_CYBERDECK_MCP_IDENTIFIER,
  cursorMcpHostPaths,
} from "../../src/providers/cursor/mcp-hosting.js";
import type { ProviderSessionTerminal } from "../../src/providers/provider.js";
import type { SessionRecord } from "../../src/domain/session.js";

const RECORDING_AGENT = fileURLToPath(new URL("../fixtures/recording-agent.mjs", import.meta.url));
const tempDirs: string[] = [];
const children = new Set<ReturnType<typeof nodeSpawn>>();
const NOW = "2026-07-21T10:00:00.000Z";

afterEach(() => {
  vi.useRealTimers();
  for (const child of children) child.kill("SIGKILL");
  children.clear();
  for (const directory of tempDirs.splice(0)) rmSync(directory, { recursive: true, force: true });
});

function tempDir(): string {
  const directory = mkdtempSync(join(tmpdir(), "cyberdeck-cursor-"));
  tempDirs.push(directory);
  return directory;
}

function request(overrides: Record<string, unknown> = {}): DispatchRequest {
  return {
    schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
    jobId: crypto.randomUUID(),
    correlationId: crypto.randomUUID(),
    request: {
      schemaVersion: CONTROL_PLANE_SCHEMA_VERSION,
      provider: "cursor",
      cwd: "/tmp/repo",
      sandbox: "read-only",
      instruction: "inspect the fixture repository",
      ...overrides,
    },
  } as DispatchRequest;
}

function fixtureSpawn(options: {
  recordPath: string;
  stdout?: string;
  stderr?: string;
  exitCode?: number;
  observe?: (command: { executable: string; args: string[] }) => void;
}): CursorSpawn {
  return (command) => {
    options.observe?.({ executable: command.executable, args: [...command.args] });
    expect(command.executable).toBe("agent");
    const child = nodeSpawn(process.execPath, [RECORDING_AGENT, ...command.args], {
      // The fixture itself runs in an existing temporary directory; `observe` captures the command
      // cwd separately, so no test ever needs the requested repository to exist.
      cwd: tempDirs[0] ?? tmpdir(),
      env: {
        ...process.env,
        CYBERDECK_FIXTURE_RECORD: options.recordPath,
        CYBERDECK_FIXTURE_MODE: "headless",
        ...(options.stdout !== undefined ? { CYBERDECK_FIXTURE_STDOUT: options.stdout } : {}),
        ...(options.stderr !== undefined ? { CYBERDECK_FIXTURE_STDERR: options.stderr } : {}),
        CYBERDECK_FIXTURE_EXIT_CODE: String(options.exitCode ?? 0),
      },
      stdio: ["pipe", "pipe", "pipe"],
    });
    children.add(child);
    child.once("exit", () => children.delete(child));
    return {
      onStdout: (listener) => child.stdout.on("data", listener),
      onStderr: (listener) => child.stderr.on("data", listener),
      onExit: (listener) => child.on("exit", listener),
      onError: (listener) => child.on("error", listener),
      endStdin: () => child.stdin.end(),
      kill: (signal) => child.kill(signal),
    };
  };
}

function nextReport(adapter: CursorJobDispatchAdapter): Promise<JobReport> {
  return new Promise((resolve) => {
    const unsubscribe = adapter.onReport((report) => {
      unsubscribe();
      resolve(report);
    });
  });
}

function controllableHandle(): CursorProcessHandle & {
  exit(code?: number | null, signal?: NodeJS.Signals | null): void;
  fail(error: Error): void;
  killed: NodeJS.Signals[];
} {
  let exitListener: (code: number | null, signal: NodeJS.Signals | null) => void = () => {};
  let errorListener: (error: Error) => void = () => {};
  const handle = {
    killed: [] as NodeJS.Signals[],
    onStdout() {},
    onStderr() {},
    onExit(listener: (code: number | null, signal: NodeJS.Signals | null) => void) {
      exitListener = listener;
    },
    onError(listener: (error: Error) => void) {
      errorListener = listener;
    },
    endStdin() {},
    kill(signal: NodeJS.Signals = "SIGTERM") {
      handle.killed.push(signal);
    },
    exit(code: number | null = 0, signal: NodeJS.Signals | null = null) {
      exitListener(code, signal);
    },
    fail(error: Error) {
      errorListener(error);
    },
  };
  return handle;
}

describe("Cursor command construction", () => {
  it("builds an interactive read-only command for a broker-owned PTY", () => {
    const command = buildCursorInteractiveCommand(request().request);
    expect(command).toEqual({
      executable: "agent",
      args: ["--workspace", "/tmp/repo", "--sandbox", "enabled", "--mode", "plan"],
      cwd: "/tmp/repo",
      env: expect.any(Object),
    });
  });

  it("adds an explicit initial prompt as Cursor's positional interactive prompt", () => {
    expect(buildCursorInteractiveCommand(request().request, { initialPrompt: "Ping back" })
      .args.slice(-1)).toEqual(["Ping back"]);
  });

  it("builds a noninteractive Scout command and marks its prompt sensitive", () => {
    const scout = buildCursorScoutCommand({
      ...request().request,
      profile: "scout",
    }, "Probe command construction");
    expect(scout.args).toEqual([
      "--print",
      "--output-format",
      "stream-json",
      "--workspace",
      "/tmp/repo",
      "--sandbox",
      "enabled",
      "--mode",
      "ask",
      "--trust",
      "Probe command construction",
    ]);
    expect(scout.transport).toBe("pipe");
    expect(scout.sensitiveArgIndexes).toEqual([scout.args.length - 1]);
    expect(scout.env).toMatchObject({
      CYBERDECK_PROCESS_ROLE: "worker",
      CYBERDECK_WORKER_MODE: "normal",
    });
    expect(scout.args).not.toContain("--stream-partial-output");
    expect(scout.args).not.toContain("/run-everything");
  });

  it("builds headless stream-json argv with the documented positional prompt", () => {
    const command = buildCursorHeadlessCommand(request().request, {
      streamPartialOutput: true,
      sourceEnvironment: {
        PATH: "/source/cursor-bin",
        UNRELATED_SENTINEL: "drop-this",
        TMUX: "drop-this",
        TMUX_PANE: "drop-this",
      },
    });
    expect(command.executable).toBe("agent");
    expect(command.args).toEqual([
      "--print",
      "--output-format",
      "stream-json",
      "--stream-partial-output",
      "--workspace",
      "/tmp/repo",
      "--sandbox",
      "enabled",
      "--mode",
      "plan",
      "inspect the fixture repository",
    ]);
    expect(command.cwd).toBe("/tmp/repo");
    expect(command.env).toMatchObject({
      PATH: "/source/cursor-bin",
      PWD: "/tmp/repo",
      CYBERDECK_PROCESS_ROLE: "worker",
      CYBERDECK_WORKER_MODE: "normal",
    });
    expect(command.env.UNRELATED_SENTINEL).toBeUndefined();
    expect(command.env.TMUX).toBeUndefined();
    expect(command.env.TMUX_PANE).toBeUndefined();
  });

  it("injects Caveman policy into the actual Cursor worker prompt", () => {
    const command = buildCursorHeadlessCommand(request({ workerMode: "caveman" }).request);
    expect(command.args.at(-1)).toContain("CAVEMAN MODE ACTIVE");
    expect(command.args.at(-1)).toContain("WORKER TASK\ninspect the fixture repository");
  });

  it("keeps workspace-write sandboxed without inventing a read-only mode", () => {
    const interactive = buildCursorInteractiveCommand(
      request({ sandbox: "workspace-write" }).request,
    );
    const headless = buildCursorHeadlessCommand(request({ sandbox: "workspace-write" }).request);
    for (const command of [interactive, headless]) {
      expect(command.args).toContain("enabled");
      expect(command.args).not.toContain("plan");
      expect(command.args).not.toContain("ask");
    }
  });

  it("grants a Cursor worker every declared writable root with --add-dir", () => {
    // Cursor sandboxes writes to `--workspace` exactly as Codex and Claude sandbox theirs, so a
    // worker whose external roots never reached the resolver started clean and then failed on the
    // git common directory and the report directory its dispatch had already declared.
    const command = buildCursorInteractiveCommand({
      ...request({ sandbox: "workspace-write" }).request,
      workspace: {
        worktreePath: "/tmp/repo/worktrees/mik-70",
        branch: "brandon/mik-70",
        baseRef: "main",
        provisioning: "worker-provisioned",
        writableRoots: ["/tmp/repo/.git", "/var/tmp/reports"],
      },
    });
    expect(command.args).toEqual([
      "--workspace",
      "/tmp/repo",
      "--sandbox",
      "enabled",
      "--add-dir",
      "/tmp/repo/.git",
      "--add-dir",
      "/var/tmp/reports",
    ]);
  });

  it("refuses to launch a read-only Cursor session that declared writable roots", () => {
    expect(() => buildCursorInteractiveCommand({
      ...request().request,
      workspace: {
        worktreePath: "/tmp/repo/worktrees/mik-70",
        branch: "brandon/mik-70",
        baseRef: "main",
        provisioning: "pre-provisioned",
        writableRoots: ["/tmp/repo/.git"],
      },
    })).toThrow(/WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE|read-only cursor session/i);
  });

  it("forwards only an explicitly supplied model and never forwards role", () => {
    const omitted = buildCursorHeadlessCommand(request({ role: "reviewer" }).request);
    expect(omitted.args).not.toContain("--model");
    expect(omitted.args).not.toContain("reviewer");

    const explicit = buildCursorHeadlessCommand(
      request({ model: "provider-native-model", role: "reviewer" }).request,
    );
    expect(explicit.args).toContain("--model");
    expect(explicit.args[explicit.args.indexOf("--model") + 1]).toBe("provider-native-model");
    expect(explicit.args).not.toContain("reviewer");
  });

  it("never emits elevated or continuity flags for normal launches", () => {
    const commands = [
      buildCursorInteractiveCommand(request().request),
      buildCursorHeadlessCommand(request().request),
    ];
    const forbidden = [
      "--force",
      "-f",
      "--yolo",
      "--auto-review",
      "--approve-mcps",
      "--trust",
      "--resume",
      "--continue",
      "--worktree",
      "--add-dir",
      "--api-key",
    ];
    for (const command of commands) {
      for (const flag of forbidden) expect(command.args).not.toContain(flag);
    }
  });
});

describe("CursorStreamDecoder", () => {
  it("reassembles partial frames and decodes multiple frames", () => {
    const decoder = new CursorStreamDecoder();
    expect(decoder.push(Buffer.from('{"seq":'))).toEqual([]);
    expect(decoder.push(Buffer.from('1}\n{"seq":2}\n'))).toEqual([
      { kind: "json", value: { seq: 1 } },
      { kind: "json", value: { seq: 2 } },
    ]);
  });

  it("surfaces malformed and truncated output without dropping valid frames", () => {
    const decoder = new CursorStreamDecoder();
    const frames = decoder.push(Buffer.from('{"seq":1}\nnot-json\n{"seq":'));
    expect(frames[0]).toEqual({ kind: "json", value: { seq: 1 } });
    expect(frames[1]?.kind).toBe("malformed");
    expect(decoder.flush()[0]?.kind).toBe("malformed");
  });
});

describe("CursorJobDispatchAdapter", () => {
  it("uses only the injected fixture spawn and emits one validated terminal report", async () => {
    const directory = tempDir();
    let observedExecutable = "";
    const interpreter: CursorResultInterpreter = (outcome) => {
      expect(outcome.frames).toHaveLength(2);
      return { result: { outcome: "completed", summary: "fixture complete", artifacts: [] } };
    };
    const adapter = new CursorJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(directory, "record.json"),
        stdout: '{"fixture":1}\n{"fixture":2}\n',
        observe: (command) => {
          observedExecutable = command.executable;
        },
      }),
      interpreter,
      now: () => NOW,
    });
    const report = nextReport(adapter);
    const dispatch = request();
    const accepted = await adapter.dispatch(dispatch);
    const settled = await report;

    expect(accepted.jobId).toBe(dispatch.jobId);
    expect(settled.result).toEqual({
      outcome: "completed",
      summary: "fixture complete",
      artifacts: [],
    });
    expect(observedExecutable).toBe("agent");
    const recording = JSON.parse(readFileSync(join(directory, "record.json"), "utf8"));
    expect(recording.stdin).toBe("");
    expect(recording.argv.at(-1)).toBe("inspect the fixture repository");
  });

  it("fails closed on a clean exit when Cursor's frame schema remains live-unverified", async () => {
    const directory = tempDir();
    const adapter = new CursorJobDispatchAdapter({
      spawn: fixtureSpawn({
        recordPath: join(directory, "record.json"),
        stdout: '{"fixture":1}\n',
      }),
      now: () => NOW,
    });
    const report = nextReport(adapter);
    await adapter.dispatch(request());
    const settled = await report;
    expect(settled.result.outcome).toBe("failed");
    if (settled.result.outcome === "failed") expect(settled.result.error.message).toMatch(/unverified/i);
  });

  it("fails deterministically on malformed output or non-zero exit", async () => {
    for (const fixture of [
      { stdout: "not-json\n", exitCode: 0 },
      { stdout: '{"fixture":1}\n', stderr: "boom", exitCode: 3 },
    ]) {
      const directory = tempDir();
      const interpreter = vi.fn<CursorResultInterpreter>(() => ({
        result: { outcome: "completed", artifacts: [] },
      }));
      const adapter = new CursorJobDispatchAdapter({
        spawn: fixtureSpawn({ recordPath: join(directory, "record.json"), ...fixture }),
        interpreter,
        now: () => NOW,
      });
      const report = nextReport(adapter);
      await adapter.dispatch(request());
      const settled = await report;
      expect(settled.result.outcome).toBe("failed");
      expect(interpreter).not.toHaveBeenCalled();
    }
  });

  it("reports cancellation once, kills the process, and cleans its running state", async () => {
    const handle = controllableHandle();
    const adapter = new CursorJobDispatchAdapter({ spawn: () => handle, now: () => NOW });
    const dispatch = request();
    const report = nextReport(adapter);
    await adapter.dispatch(dispatch);
    const cancelled = await adapter.cancel({
      schemaVersion: 1,
      jobId: dispatch.jobId,
      correlationId: dispatch.correlationId,
      reason: "operator stop",
    });
    expect(cancelled.accepted).toBe(true);
    expect(handle.killed).toEqual(["SIGTERM"]);
    handle.exit(null, "SIGTERM");
    expect((await report).result).toEqual({ outcome: "cancelled", reason: "operator stop" });
    expect(adapter.activeJobCount).toBe(0);
  });

  it("times out, kills, and reports timedOut without provider interpretation", async () => {
    vi.useFakeTimers();
    const handle = controllableHandle();
    const interpreter = vi.fn<CursorResultInterpreter>();
    const adapter = new CursorJobDispatchAdapter({
      spawn: () => handle,
      interpreter,
      timeoutMs: 50,
      now: () => NOW,
    });
    const report = nextReport(adapter);
    await adapter.dispatch(request());
    await vi.advanceTimersByTimeAsync(50);
    expect(handle.killed).toEqual(["SIGTERM"]);
    handle.exit(null, "SIGTERM");
    expect((await report).result.outcome).toBe("timedOut");
    expect(interpreter).not.toHaveBeenCalled();
    expect(adapter.activeJobCount).toBe(0);
  });

  it("turns a process error into one failed report and cleanup", async () => {
    const handle = controllableHandle();
    const adapter = new CursorJobDispatchAdapter({ spawn: () => handle, now: () => NOW });
    const report = nextReport(adapter);
    await adapter.dispatch(request());
    handle.fail(new Error("fixture spawn failure"));
    const settled = await report;
    expect(settled.result.outcome).toBe("failed");
    expect(adapter.activeJobCount).toBe(0);
    handle.exit(1, null);
  });

  it("rejects duplicate dispatch before constructing a second process", async () => {
    const handle = controllableHandle();
    const spawn = vi.fn<CursorSpawn>(() => handle);
    const adapter = new CursorJobDispatchAdapter({ spawn, now: () => NOW });
    const dispatch = request();
    await adapter.dispatch(dispatch);
    await expect(adapter.dispatch(dispatch)).rejects.toThrow(/already dispatched/i);
    expect(spawn).toHaveBeenCalledTimes(1);
    handle.exit(0, null);
  });

  it("registers through A1/A2's open provider and adapter seams without A-owned edits", async () => {
    const registry = new InMemoryProviderRegistry();
    registry.register(CURSOR_PROVIDER_DESCRIPTOR);
    const handle = controllableHandle();
    const adapter = new CursorJobDispatchAdapter({ spawn: () => handle, now: () => NOW });
    const plane = new JobControlPlane({ registry, now: () => NOW });
    plane.registerAdapter(adapter);

    const submitted = await plane.submit({
      request: request().request,
      idempotencyKey: "cursor-fixture",
    });
    expect(submitted.job.request.provider).toBe("cursor");
    expect(submitted.job.lifecycle.status).toBe("dispatched");
    handle.exit(0, null);
    await plane.whenIdle();
  });
});

function sessionRecord(overrides: Partial<SessionRecord> = {}): SessionRecord {
  const now = new Date().toISOString();
  return {
    id: crypto.randomUUID(),
    provider: "cursor",
    cwd: "/tmp/repo",
    detached: true,
    sandbox: "read-only",
    model: "composer-2.5",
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

/** A launch record proving the session's conversation was opened under its own id. */
function boundLaunchRecord(record: SessionRecord, args: string[]): SessionRecord {
  return {
    ...record,
    launchRecord: {
      mode: "launch",
      transport: "pty",
      resolvedAt: NOW,
      executable: "agent",
      args,
      cwd: record.cwd,
      cyberdeckEnv: {},
      inheritedEnvCount: 0,
      truncated: false,
    },
  };
}

function recordingTerminal(): {
  terminal: ProviderSessionTerminal;
  writes: string[];
  snapshot: { text: string };
} {
  const writes: string[] = [];
  const snapshot = { text: "" };
  return {
    writes,
    snapshot,
    terminal: {
      snapshot: () => Buffer.from(snapshot.text),
      write: (data) => writes.push(data.toString("utf8")),
      wait: async () => {},
    },
  };
}

describe("Cursor interactive session adapter", () => {
  it("binds one chat id so launch and resume reopen the same conversation", () => {
    const adapter = new CursorProviderAdapter();
    const record = sessionRecord();
    const launch = adapter.buildLaunchSpec(record, "Inspect HistoryView");

    expect(launch.args.slice(-3)).toEqual(["--resume", record.id, "Inspect HistoryView"]);

    const resume = adapter.buildResumeSpec(boundLaunchRecord(record, launch.args));
    expect(resume.args).toEqual(launch.args.slice(0, -1));
    expect(resume.args).toContain(record.id);
  });

  it("refuses to resume a thread whose conversation was never bound", () => {
    const adapter = new CursorProviderAdapter();
    const unbound = boundLaunchRecord(sessionRecord(), [
      "--workspace",
      "/tmp/repo",
      "--sandbox",
      "enabled",
    ]);

    expect(() => adapter.buildResumeSpec(unbound)).toThrow(
      expect.objectContaining({ code: "SESSION_RESUME_UNAVAILABLE" }),
    );
    expect(() => adapter.buildResumeSpec(sessionRecord())).toThrow(
      expect.objectContaining({ code: "SESSION_RESUME_UNAVAILABLE" }),
    );
  });

  it("never resumes a Scout", () => {
    const scout = sessionRecord({ profile: "scout" });
    expect(() => new CursorProviderAdapter().buildResumeSpec(scout)).toThrow(
      expect.objectContaining({ code: "SESSION_RESUME_UNAVAILABLE" }),
    );
  });

  it("refuses unified agent-host before any legacy flags, permissions, or Scout grant can run", async () => {
    const directory = tempDir();
    writeFileSync(join(directory, "agent-host"), "fixture", { mode: 0o700 });
    for (const name of ["grok", "agent"]) symlinkSync("agent-host", join(directory, name));
    const adapter = new CursorProviderAdapter({ directory, sourceEnvironment: { PATH: directory } });
    const row = sessionRecord();
    await expect(adapter.prepareLaunch(row, adapter.buildLaunchSpec(row))).rejects.toMatchObject({
      code: "PROVIDER_EXECUTABLE_MISMATCH",
    });
  });

  it("hosts the Cyberdeck MCP server for an orchestrator without touching the workspace", async () => {
    const directory = tempDir();
    const adapter = new CursorProviderAdapter({
      directory, sourceEnvironment: { PATH: "/usr/bin:/bin" },
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    const record = sessionRecord({ kind: "orchestrator", providerInstructions: "guidance" });
    const spec = adapter.buildLaunchSpec(record);
    const paths = cursorMcpHostPaths(record.id, { directory });

    expect(spec.args).toEqual(expect.arrayContaining(["--plugin-dir", paths.pluginDirectory]));
    expect(spec.env.CURSOR_CONFIG_DIR).toBe(paths.configDirectory);
    // The operator's own Cursor state is never named, and neither is the repository's.
    expect(spec.args.join(" ")).not.toContain(join(homedir(), ".cursor"));
    expect(spec.args.join(" ")).not.toContain(join(record.cwd, ".cursor"));

    await adapter.prepareLaunch(record, spec);
    const mcp = JSON.parse(readFileSync(join(paths.pluginDirectory, ".mcp.json"), "utf8"));
    expect(mcp.mcpServers.cyberdeck).toEqual({
      command: "/node",
      args: ["/cyberdeck.js", "mcp", "--actor-session", record.id],
    });
    const config = JSON.parse(readFileSync(join(paths.configDirectory, "cli-config.json"), "utf8"));
    expect(config.permissions.allow).toEqual([`Mcp(${CURSOR_CYBERDECK_MCP_IDENTIFIER}:*)`]);
    expect(readFileSync(join(paths.pluginDirectory, ".cursor-plugin", "plugin.json"), "utf8"))
      .toContain("cyberdeck");
    expect(existsSync(join(paths.pluginDirectory, "hooks", "hooks.json"))).toBe(false);

    // Rebuildable and removable any number of times: the broker prepares on every resume and
    // cleans up on every exit.
    await adapter.prepareLaunch(record, spec);
    await adapter.cleanupLaunch(record);
    await adapter.cleanupLaunch(record);
    expect(existsSync(paths.pluginDirectory)).toBe(false);
    await adapter.prepareLaunch(record, spec);
    expect(existsSync(join(paths.pluginDirectory, ".mcp.json"))).toBe(true);
  });

  it("installs orchestrator notice hooks on launch/resume and removes them on worker launch", async () => {
    const directory = tempDir();
    const adapter = new CursorProviderAdapter({
      directory, sourceEnvironment: { PATH: "/usr/bin:/bin" },
      stateDirectory: "/state/dir",
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    const record = sessionRecord({ kind: "orchestrator" });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);
    const plugin = cursorMcpHostPaths(record.id, { directory }).pluginDirectory;
    const hooksPath = join(plugin, "hooks", "hooks.json");
    const contents = readFileSync(hooksPath, "utf8");
    expect(JSON.parse(contents)).toEqual({ version: 1, hooks: {
      postToolUse: [{
        command: `/node /cli/notice-hook-entry.js --actor-session ${record.id}`
          + " --state-directory /state/dir --format cursor --event postToolUse",
        timeout: 2,
      }],
      postToolUseFailure: [{
        command: `/node /cli/notice-hook-entry.js --actor-session ${record.id}`
          + " --state-directory /state/dir --format cursor --event postToolUseFailure",
        timeout: 2,
      }],
    } });
    const resumed = boundLaunchRecord(record, spec.args);
    await adapter.prepareLaunch(resumed, adapter.buildResumeSpec(resumed));
    expect(readFileSync(hooksPath, "utf8")).toBe(contents);
    const worker = { ...record, kind: "worker" } as const;
    await adapter.prepareLaunch(worker, adapter.buildLaunchSpec(worker));
    expect(existsSync(hooksPath)).toBe(false);
    expect(existsSync(join(plugin, ".mcp.json"))).toBe(true);
  });

  it("omits notice hooks without MCP even with a state directory", async () => {
    const directory = tempDir();
    const adapter = new CursorProviderAdapter({ directory, stateDirectory: "/state/dir", sourceEnvironment: { PATH: "/usr/bin:/bin" } });
    const record = sessionRecord({ kind: "orchestrator" });
    const spec = adapter.buildLaunchSpec(record);
    await adapter.prepareLaunch(record, spec);
    expect(spec.args).not.toContain("--plugin-dir");
    expect(existsSync(cursorMcpHostPaths(record.id, { directory }).pluginDirectory)).toBe(false);
  });

  it("offers the MCP server only to sessions Cyberdeck orchestrates", async () => {
    const directory = tempDir();
    const adapter = new CursorProviderAdapter({
      directory, sourceEnvironment: { PATH: "/usr/bin:/bin" },
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    const plain = sessionRecord();
    const spec = adapter.buildLaunchSpec(plain);

    expect(spec.args).not.toContain("--plugin-dir");
    expect(spec.env.CURSOR_CONFIG_DIR).toBeUndefined();
    await adapter.prepareLaunch(plain, spec);
    expect(existsSync(cursorMcpHostPaths(plain.id, { directory }).pluginDirectory)).toBe(false);
  });

  it("delivers provider instructions as the first message rather than dropping them", async () => {
    const adapter = new CursorProviderAdapter({ inputCommitDelayMs: 0 });
    const record = sessionRecord({
      kind: "orchestrator",
      providerInstructions: "You are the user's Cyberdeck orchestrator.",
    });
    const { terminal, writes } = recordingTerminal();

    // Deferred even in prompt mode, so the instructions cannot arrive after a positional prompt.
    expect(adapter.deferInitialPrompt(record)).toBe(true);
    expect(adapter.buildLaunchSpec(record).args).not.toContain(record.providerInstructions);

    await adapter.initializeSession(record, terminal);
    expect(writes[0]).toBe("You are the user's Cyberdeck orchestrator.");
  });

  it("keeps Scouts one-shot with no instructions, plugin, or deferral", async () => {
    const adapter = new CursorProviderAdapter({
      mcp: { nodePath: "/node", cliPath: "/cyberdeck.js" },
    });
    const scout = sessionRecord({
      kind: "worker",
      profile: "scout",
      providerInstructions: "guidance",
    });
    const { terminal, writes } = recordingTerminal();

    expect(adapter.deferInitialPrompt(scout)).toBe(false);
    await adapter.initializeSession(scout, terminal);
    expect(writes).toEqual([]);
    expect(adapter.buildLaunchSpec(scout, "Probe the repository").args)
      .not.toContain("--plugin-dir");
  });
});
