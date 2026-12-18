import { describe, expect, it, vi } from "vitest";
import { createProgram, openFleetCockpit } from "../src/cli/full-program.js";
import {
  cliEntrypointFromModulePath,
  projectRootFromModulePath,
} from "../src/cli/runtime.js";
import type { OrchestratorManagerResult } from "../src/orchestration/orchestrator-manager.js";
import { preflightCockpit, type SpawnSyncLike } from "../src/tmux/cockpit.js";

function quietCommand(name: string) {
  const command = createProgram().commands.find((candidate) => candidate.name() === name)!;
  return command.exitOverride().configureOutput({ writeOut: () => {}, writeErr: () => {} });
}

function orchestratorResult(created: boolean): OrchestratorManagerResult {
  const now = "2026-07-22T12:00:00.000Z";
  const sessionId = "11111111-1111-4111-8111-111111111111";
  const cwd = process.cwd();
  const scope = { kind: "workspace" as const, cwd };
  return {
    created,
    session: {
      id: sessionId,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd,
      detached: true,
      sandbox: "read-only",
      role: "orchestrator",
      kind: "orchestrator",
      providerInstructions: "guidance",
      createdAt: now,
      updatedAt: now,
      executionState: "active",
      attachmentState: "detached",
      pid: 123,
      exitCode: null,
      childIds: [],
    },
    binding: {
      key: `workspace:${cwd}`,
      kind: "primary",
      sessionId,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd,
      sandbox: "read-only",
      scope,
      grant: { subjectSessionId: sessionId, capabilities: ["thread.list"], scope },
      createdAt: now,
      updatedAt: now,
    },
  };
}

describe("projectRootFromModulePath", () => {
  it.each([
    ["compiled layout", "/workspace/cyberdeck/dist/src/cli/runtime.js", "/workspace/cyberdeck"],
    ["tsx layout", "/workspace/cyberdeck/src/cli/runtime.ts", "/workspace/cyberdeck"],
    ["compiled layout whose root is named dist", "/workspace/dist/dist/src/cli/runtime.js", "/workspace/dist"],
    ["tsx layout whose root is named dist", "/workspace/dist/src/cli/runtime.ts", "/workspace/dist"],
  ])("resolves %s", (_layout, modulePath, expected) => {
    expect(projectRootFromModulePath(modulePath)).toBe(expected);
  });
});

describe("cliEntrypointFromModulePath", () => {
  it.each([
    ["compiled layout", "/workspace/cyberdeck/dist/src/cli/runtime.js", "/workspace/cyberdeck/dist/src/cli.js"],
    ["tsx layout", "/workspace/cyberdeck/src/cli/runtime.ts", "/workspace/cyberdeck/src/cli.ts"],
  ])("resolves %s", (_layout, modulePath, expected) => {
    expect(cliEntrypointFromModulePath(modulePath)).toBe(expected);
  });
});

describe("Cyberdeck CLI", () => {
  it("opens the fleet when invoked without a subcommand", async () => {
    const runDefault = vi.fn(async () => {});

    await createProgram({ runDefault }).parseAsync([], { from: "user" });

    expect(runDefault).toHaveBeenCalledOnce();
  });

  it("exposes a graceful broker restart command", async () => {
    const restartBroker = vi.fn(async () => {});
    const program = createProgram({ restartBroker });
    const broker = program.commands.find((candidate) => candidate.name() === "broker")!;
    const restart = broker.commands.find((candidate) => candidate.name() === "restart")!;

    await restart.parseAsync([], { from: "user" });

    expect(restartBroker).toHaveBeenCalledOnce();
  });

  it("exposes the quiet window-scoped nvim layout rebalance subprocess", async () => {
    const rebalanceNvimLayout = vi.fn();
    const program = createProgram({ rebalanceNvimLayout });
    const group = program.commands.find((candidate) => candidate.name() === "nvim-layout")!;
    const rebalance = group.commands.find((candidate) => candidate.name() === "rebalance")!;

    await rebalance.parseAsync(["-w", "@7"], { from: "user" });

    expect(rebalanceNvimLayout).toHaveBeenCalledWith("@7");
  });

  it("requires explicit confirmation before pruning the legacy transcript", async () => {
    const pruneLegacyTranscript = vi.fn(async () => ({
      path: "/tmp/state/threads/transcript.jsonl",
      removed: true,
    }));
    const program = createProgram({ pruneLegacyTranscript });
    const transcript = program.commands.find((candidate) => candidate.name() === "transcript")!;
    const prune = transcript.commands.find((candidate) => candidate.name() === "prune-legacy")!
      .exitOverride()
      .configureOutput({ writeOut: () => {}, writeErr: () => {} });

    await expect(prune.parseAsync([], { from: "user" })).rejects.toMatchObject({
      code: "commander.missingMandatoryOptionValue",
    });
    expect(pruneLegacyTranscript).not.toHaveBeenCalled();

    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    try {
      await prune.parseAsync(["--confirm-delete-legacy-transcript"], { from: "user" });
    } finally {
      write.mockRestore();
    }
    expect(pruneLegacyTranscript).toHaveBeenCalledOnce();
  });

  it("records a transcript rebind for the session named on its own command line", async () => {
    const rebindClaudeTranscript = vi.fn(async () => ({
      recorded: false,
      reason: "unreadable-payload",
    } as const));
    const program = createProgram({ rebindClaudeTranscript });
    const transcript = program.commands.find((candidate) => candidate.name() === "transcript")!;
    const rebind = transcript.commands.find((candidate) => candidate.name() === "rebind")!
      .exitOverride()
      .configureOutput({ writeOut: () => {}, writeErr: () => {} });

    await expect(rebind.parseAsync([], { from: "user" })).rejects.toMatchObject({
      code: "commander.missingMandatoryOptionValue",
    });

    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    try {
      await rebind.parseAsync(
        ["--actor-session", "session-1", "--state-directory", "/tmp/state"],
        { from: "user" },
      );
    } finally {
      write.mockRestore();
    }
    // A payload it cannot use is reported, never thrown: the hook runs inside the worker's session.
    expect(rebindClaudeTranscript).toHaveBeenCalledWith({
      sessionId: "session-1",
      stateDirectory: "/tmp/state",
    });
  });

  it("requires explicit provider and cwd for start", async () => {
    await expect(
      quietCommand("start").parseAsync(["--cwd", "/tmp/repo"], { from: "user" }),
    ).rejects.toMatchObject({ code: "commander.missingMandatoryOptionValue" });
    await expect(
      quietCommand("start").parseAsync(["--provider", "codex"], { from: "user" }),
    ).rejects.toMatchObject({ code: "commander.missingMandatoryOptionValue" });
  });

  it("requires parent, provider, and cwd for delegation", async () => {
    await expect(
      quietCommand("delegate").parseAsync(["--parent", crypto.randomUUID(), "--cwd", "/tmp/repo"], { from: "user" }),
    ).rejects.toMatchObject({ code: "commander.missingMandatoryOptionValue" });
  });

  it("defines no default model, role, or workflow", () => {
    const program = createProgram();
    for (const commandName of ["start", "delegate"]) {
      const command = program.commands.find((candidate) => candidate.name() === commandName)!;
      expect(command.options.find(({ long }) => long === "--model")?.defaultValue).toBeUndefined();
      expect(command.options.find(({ long }) => long === "--role")?.defaultValue).toBeUndefined();
      expect(command.options.find(({ long }) => long === "--approval-mode")?.defaultValue).toBeUndefined();
      expect(command.options.some(({ long }) => long === "--workflow")).toBe(false);
    }
  });

  it("states the Fable boundary in help", () => {
    let help = "";
    const program = createProgram().configureOutput({ writeOut: (chunk) => { help += chunk; } });
    program.outputHelp();
    expect(help).toContain("operator-selected Fable starts are allowed");
    expect(help).toContain("worker.start.fable grant");
  });

  it("preflights tmux before ensuring an orchestrator", async () => {
    const order: string[] = [];
    const ensureOrchestrator = vi.fn(async () => {
      order.push("ensure");
      return orchestratorResult(false);
    });
    const launchCockpit = vi.fn(() => order.push("present"));
    const program = createProgram({
      preflightCockpit: () => {
        order.push("preflight");
        return { tmuxVersion: "tmux 3.5a", presentationCommand: "switch-client" };
      },
      ensureOrchestrator,
      launchCockpit,
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await cockpit.parseAsync([], { from: "user" });

    expect(order).toEqual(["preflight", "ensure", "present"]);
    expect(ensureOrchestrator).toHaveBeenCalledWith(expect.objectContaining({ scope: "fleet" }));
    expect(launchCockpit).toHaveBeenCalledWith(expect.objectContaining({
      preflight: { tmuxVersion: "tmux 3.5a", presentationCommand: "switch-client" },
    }));
  });

  // Fleet's picker offers every catalog provider, so first-launch cockpit has to accept the same
  // set or an operator can pick an orchestrator in one entry point and not the other.
  it.each(["codex", "claude", "cursor"])(
    "accepts %s as an explicit cockpit orchestrator provider",
    async (provider) => {
      const ensureOrchestrator = vi.fn(async () => orchestratorResult(false));
      const program = createProgram({
        preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "switch-client" }),
        ensureOrchestrator,
        launchCockpit: vi.fn(),
      });
      const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

      await cockpit.parseAsync(["--orchestrator", provider], { from: "user" });

      expect(ensureOrchestrator).toHaveBeenCalledWith(expect.objectContaining({ provider }));
    },
  );

  it("names every selectable provider when refusing an unsupported cockpit orchestrator", async () => {
    const ensureOrchestrator = vi.fn(async () => orchestratorResult(false));
    const program = createProgram({ ensureOrchestrator });
    const cockpit = program.commands
      .find((candidate) => candidate.name() === "cockpit")!
      .exitOverride()
      .configureOutput({ writeOut: () => {}, writeErr: () => {} });

    await expect(cockpit.parseAsync(["--orchestrator", "unknown-provider"], { from: "user" }))
      .rejects.toThrow("orchestrator provider must be codex, claude, cursor, antigravity");
    expect(ensureOrchestrator).not.toHaveBeenCalled();
  });

  it("creates and presents a Fleet-selected orchestrator through the cockpit transaction", async () => {
    const order: string[] = [];
    const result = orchestratorResult(true);
    const create = vi.fn(async () => {
      order.push("create");
      return result;
    });
    const present = vi.fn(() => order.push("present"));

    await expect(openFleetCockpit({
      type: "create",
      cockpitCwd: "/repo/cockpit",
      request: {
        provider: "codex",
        model: "gpt-5.6-sol",
        effort: "high",
        cwd: "/repo/provider",
        scope: "fleet",
      },
    }, {
      preflight: () => {
        order.push("preflight");
        return { tmuxVersion: "tmux 3.5a", presentationCommand: "switch-client" };
      },
      create,
      resume: vi.fn(),
      stop: vi.fn(),
      present,
    })).resolves.toBe(result.session);

    expect(order).toEqual(["preflight", "create", "present"]);
    expect(present).toHaveBeenCalledWith(expect.objectContaining({
      cwd: "/repo/cockpit",
      orchestratorSessionId: result.session.id,
    }));
  });

  it.each([
    { type: "create", hostPaneId: "%4" },
    { type: "existing", hostPaneId: "%4" },
    { type: "create", hostPaneId: undefined },
    { type: "existing", hostPaneId: undefined },
  ] as const)("does not open a $type Orc when the tmux socket is missing (pane $hostPaneId)", async ({ type, hostPaneId }) => {
    const result = orchestratorResult(false);
    const spawnSync: SpawnSyncLike = (_command, args) => args[0] === "-V"
      ? { status: 0, stdout: "tmux 3.6a\n" }
      : { status: 1, stderr: "error connecting to /tmp/missing (No such file or directory)\n" };
    const services = {
      preflight: () => preflightCockpit({
        spawnSync, insideTmux: true,
        ...(hostPaneId === undefined ? {} : { hostPaneId }),
      }),
      create: vi.fn(async () => result),
      resume: vi.fn(async () => result.session),
      stop: vi.fn(async () => {}),
      present: vi.fn(),
    };
    const target = type === "create"
      ? { type, cockpitCwd: "/repo", request: { provider: "codex" as const, model: "gpt-5.6-sol", cwd: "/repo", scope: "fleet" as const } }
      : { type, cockpitCwd: "/repo", session: result.session, requiresResume: true };

    await expect(openFleetCockpit(target, services)).rejects.toThrow("No such file or directory");
    expect(services.create).not.toHaveBeenCalled();
    expect(services.resume).not.toHaveBeenCalled();
    expect(services.stop).not.toHaveBeenCalled();
    expect(services.present).not.toHaveBeenCalled();
  });

  it("rolls back only a newly created Fleet orchestrator when cockpit presentation fails", async () => {
    const result = orchestratorResult(true);
    const stop = vi.fn(async () => {});

    await expect(openFleetCockpit({
      type: "create",
      cockpitCwd: "/repo/cockpit",
      request: {
        provider: "codex",
        model: "gpt-5.6-sol",
        cwd: "/repo/provider",
        scope: "fleet",
      },
    }, {
      preflight: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      create: vi.fn(async () => result),
      resume: vi.fn(),
      stop,
      present: () => { throw new Error("presentation failed"); },
    })).rejects.toThrow("presentation failed");

    expect(stop).toHaveBeenCalledWith(result.session.id);
  });

  it("resumes an interrupted selected orchestrator before focusing its cockpit pane", async () => {
    const session = orchestratorResult(false).session;
    const resumed = { ...session, executionState: "active" as const };
    const order: string[] = [];

    await expect(openFleetCockpit({
      type: "existing",
      session: { ...session, executionState: "cancelled", attentionState: "interrupted" },
      cockpitCwd: "/repo/cockpit",
      requiresResume: true,
    }, {
      preflight: () => {
        order.push("preflight");
        return { tmuxVersion: "tmux 3.5a", presentationCommand: "switch-client" };
      },
      create: vi.fn(),
      resume: vi.fn(async () => {
        order.push("resume");
        return resumed;
      }),
      stop: vi.fn(),
      present: () => { order.push("present"); },
    })).resolves.toBe(resumed);

    expect(order).toEqual(["preflight", "resume", "present"]);
  });

  it("keeps workspace orchestration as an explicit isolation option", async () => {
    const ensureOrchestrator = vi.fn(async () => orchestratorResult(false));
    const program = createProgram({
      preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      ensureOrchestrator,
      launchCockpit: vi.fn(),
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await cockpit.parseAsync(["--scope", "workspace", "--orchestrator", "codex"], { from: "user" });

    expect(ensureOrchestrator).toHaveBeenCalledWith(expect.objectContaining({ scope: "workspace" }));
  });

  it("forwards explicit orchestrator effort from the long command", async () => {
    const ensureOrchestrator = vi.fn(async () => orchestratorResult(false));
    const program = createProgram({
      preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      ensureOrchestrator,
      launchCockpit: vi.fn(),
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await cockpit.parseAsync([
      "--orchestrator", "codex",
      "--model", "gpt-5.6-sol",
      "--effort", "xhigh",
    ], { from: "user" });

    expect(ensureOrchestrator).toHaveBeenCalledWith(expect.objectContaining({ effort: "xhigh" }));
  });

  it("stops a newly created orchestrator when cockpit presentation fails", async () => {
    const stopSession = vi.fn(async () => {});
    const program = createProgram({
      preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      ensureOrchestrator: vi.fn(async () => orchestratorResult(true)),
      launchCockpit: () => { throw new Error("presentation failed"); },
      stopSession,
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await expect(cockpit.parseAsync([], { from: "user" })).rejects.toThrow("presentation failed");
    expect(stopSession).toHaveBeenCalledWith("11111111-1111-4111-8111-111111111111");
  });

  it("preserves a reused orchestrator when cockpit presentation fails", async () => {
    const stopSession = vi.fn(async () => {});
    const program = createProgram({
      preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      ensureOrchestrator: vi.fn(async () => orchestratorResult(false)),
      launchCockpit: () => { throw new Error("presentation failed"); },
      stopSession,
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await expect(cockpit.parseAsync([], { from: "user" })).rejects.toThrow("presentation failed");
    expect(stopSession).not.toHaveBeenCalled();
  });

  it("keeps presentation failure primary when stopping a new orchestrator also fails", async () => {
    const program = createProgram({
      preflightCockpit: () => ({ tmuxVersion: "tmux 3.5a", presentationCommand: "attach-session" }),
      ensureOrchestrator: vi.fn(async () => orchestratorResult(true)),
      launchCockpit: () => { throw new Error("presentation failed"); },
      stopSession: vi.fn(async () => { throw new Error("broker disconnected"); }),
    });
    const cockpit = program.commands.find((candidate) => candidate.name() === "cockpit")!;

    await expect(cockpit.parseAsync([], { from: "user" })).rejects.toThrow(
      "presentation failed; cleanup also failed to stop the newly created orchestrator: broker disconnected",
    );
  });

  it("exposes workspace-scoped orchestrator binding reset", async () => {
    const resetOrchestrator = vi.fn(async () => ({
      key: "workspace:/Users/brandon",
      reset: true,
      sessionId: "11111111-1111-4111-8111-111111111111",
    }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ resetOrchestrator });
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;
    const reset = orchestrator.commands.find((candidate) => candidate.name() === "reset")!;

    try {
      await reset.parseAsync(["--scope", "workspace", "--cwd", "/Users/brandon"], { from: "user" });
    } finally {
      write.mockRestore();
    }

    expect(resetOrchestrator).toHaveBeenCalledWith({ cwd: "/Users/brandon", scope: "workspace" });
  });

  it("resets the fleet binding by default", async () => {
    const resetOrchestrator = vi.fn(async () => ({ key: "fleet", reset: false }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ resetOrchestrator });
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;
    const reset = orchestrator.commands.find((candidate) => candidate.name() === "reset")!;

    try {
      await reset.parseAsync([], { from: "user" });
    } finally {
      write.mockRestore();
    }

    expect(resetOrchestrator).toHaveBeenCalledWith(expect.objectContaining({ scope: "fleet" }));
  });

  it("enables Fable workers on the fleet binding through the operator CLI", async () => {
    const fableWorkers = vi.fn(async () => ({
      key: "fleet",
      configured: true,
      enabled: true,
      sessionId: "11111111-1111-4111-8111-111111111111",
    }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ fableWorkers });
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;
    const command = orchestrator.commands.find((candidate) => candidate.name() === "fable-workers")!;

    try {
      await command.parseAsync(["on"], { from: "user" });
    } finally {
      write.mockRestore();
    }

    expect(fableWorkers).toHaveBeenCalledWith(expect.objectContaining({
      scope: "fleet",
      enabled: true,
    }));
  });

  it("switches peer creation off on the fleet binding through the operator CLI", async () => {
    const peerCreate = vi.fn(async () => ({
      key: "fleet",
      configured: true,
      enabled: false,
      sessionId: "11111111-1111-4111-8111-111111111111",
    }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ peerCreate });
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;
    const command = orchestrator.commands.find((candidate) => candidate.name() === "peer-create")!;

    try {
      await command.parseAsync(["off"], { from: "user" });
      expect(write).toHaveBeenCalledWith(expect.stringContaining("approval: required per create (operator quote journaled)"));
    } finally {
      write.mockRestore();
    }

    expect(peerCreate).toHaveBeenCalledWith(expect.objectContaining({ scope: "fleet", enabled: false }));
  });

  it("offers no Cursor worker toggle at all through the operator CLI", () => {
    const program = createProgram({});
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;

    // MIK-96: Cursor dispatch is ungated, so there is nothing here to switch on or off. A command
    // that still existed would be an off-switch the error text could send an operator after.
    expect(orchestrator.commands.map((candidate) => candidate.name())).not.toContain("cursor-workers");
    expect(program.helpInformation()).not.toContain("worker.start.cursor");
  });

  it("enables the box-wide Caveman worker default through the operator CLI", async () => {
    const cavemanWorkers = vi.fn(async () => ({
      scope: "box" as const,
      enabled: true,
    }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ cavemanWorkers });
    const orchestrator = program.commands.find((candidate) => candidate.name() === "orchestrator")!;
    const command = orchestrator.commands.find((candidate) => candidate.name() === "caveman-workers")!;

    try {
      await command.parseAsync(["on"], { from: "user" });
    } finally {
      write.mockRestore();
    }

    expect(cavemanWorkers).toHaveBeenCalledWith({ enabled: true });
  });

  it("grants exact-root Scout egress through an operator-only CLI command", async () => {
    const scoutEgress = vi.fn(async (request: { root: string; enabled?: boolean }) => ({
      root: request.root,
      enabled: request.enabled === true,
    }));
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const program = createProgram({ scoutEgress });
    const command = program.commands.find((candidate) => candidate.name() === "scout-egress")!;
    const on = command.commands.find((candidate) => candidate.name() === "on")!;

    try {
      await on.parseAsync(["--root", "/Users/brandon/code/personal/cyberdeck"], {
        from: "user",
      });
    } finally {
      write.mockRestore();
    }

    expect(scoutEgress).toHaveBeenCalledWith({
      root: "/Users/brandon/code/personal/cyberdeck",
      enabled: true,
    });
  });
});

 it("routes explicit Strigoi enablement and status without an Alfred entity", async () => {
  const strigoi = vi.fn(async () => ({}));
  const program = createProgram({ strigoi });
  vi.spyOn(console, "log").mockImplementation(() => {});
  await program.parseAsync(["strigoi", "enable", "--provider", "codex", "--model", "gpt-5.6-sol", "--cwd", "/repo", "--effort", "high"], { from: "user" });
  expect(strigoi).toHaveBeenCalledWith("configure", expect.objectContaining({ provider: "codex", model: "gpt-5.6-sol", cwd: "/repo", effort: "high" }));
  await program.parseAsync(["strigoi", "status"], { from: "user" });
  expect(strigoi).toHaveBeenLastCalledWith("inspect", {});
  expect(program.commands.some(c => c.name() === "alfred")).toBe(false);
  vi.restoreAllMocks();
});

it("routes resident lifecycle, renewal, durable say and read-only watch explicitly", async () => {
  const strigoi = vi.fn(async () => ({ state: { incarnation: 3 } })), strigoiWatch = vi.fn(async () => 0);
  const log = vi.spyOn(console, "log").mockImplementation(() => {});
  const program = createProgram({ strigoi, strigoiWatch });
  for (const command of ["suspend", "resume", "disable"]) {
    await program.parseAsync(["strigoi", command, "--mutation-id", "stable"], { from: "user" });
    expect(strigoi).toHaveBeenLastCalledWith(command, { mutationId: "stable" });
  }
  await program.parseAsync(["strigoi", "renew", "--mutation-id", "renew-stable"], { from: "user" });
  expect(strigoi).toHaveBeenLastCalledWith("renew", { expectedIncarnation: 3, reason: "operator-request", mutationId: "renew-stable" });
  await program.parseAsync(["strigoi", "say", "continue", "--message-id", "message-stable"], { from: "user" });
  expect(strigoi).toHaveBeenLastCalledWith("submit", { message: "continue", messageId: "message-stable" });
  await program.parseAsync(["strigoi", "watch"], { from: "user" });
  expect(strigoiWatch).toHaveBeenCalledOnce(); log.mockRestore();
});
