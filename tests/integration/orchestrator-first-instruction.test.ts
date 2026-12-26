import { randomUUID } from "node:crypto";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SessionRegistry } from "../../src/broker/session-registry.js";
import { BrokerRuntimeConfigSchema } from "../../src/config.js";
import type { SessionRuntime } from "../../src/domain/session-runtime.js";
import type { ProviderLaunchSpec } from "../../src/orchestration/session/provider-ports.js";
import type { SessionRegistryOptions } from "../../src/orchestration/session/session-registry-ports.js";
import type { CaptureWorkerTurns, ObservedWorkerTurn, WorkerTurnObservation } from "../../src/orchestration/session/worker-turn-ports.js";
import { InstructionQueue } from "../../src/orchestration/instruction-queue.js";
import { OrchestratorManager } from "../../src/orchestration/orchestrator-manager.js";
import { OrchestratorPeerService } from "../../src/orchestration/orchestrator-peer-service.js";
import { fallbackWorkerCapabilities } from "../../src/orchestration/worker-capabilities.js";
import { InstructionStore } from "../../src/persistence/instruction-store.js";
import { OrchestratorStore } from "../../src/persistence/orchestrator-store.js";
import { SessionStore } from "../../src/persistence/session-store.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { ClaudeProviderAdapter } from "../../src/providers/claude.js";
import { CodexProviderAdapter } from "../../src/providers/codex.js";
import { GrokProviderAdapter } from "../../src/providers/grok/session-adapter.js";
import { AntigravityProviderAdapter } from "../../src/providers/antigravity/session-adapter.js";
import { publishBinding, type GrokConfig } from "../../src/providers/grok/binding.js";
import { grokTurnWriter } from "../../src/persistence/grok-turns.js";
import { runNoticeHookEntry } from "../../src/cli/notice-hook-entry.js";
import { nativeTurnIdentity } from "../../src/orchestration/session/worker-turn-native-state.js";
import { recoverInitialInstruction } from "../../src/orchestration/session/recover-initial-instruction.js";
import { WorkerTurnObservationAdapter } from "../../src/runtime/worker-turn-observation-adapter.js";
import { ModalAnswerPolicy } from "../../src/orchestration/modal-answer-policy.js";
import { answerOrchestratorModal } from "../../src/orchestration/orchestrator-modal-service.js";
import { CLAUDE_TRUST_WARNED, CLAUDE_TRUST_BACKSTOP } from "../fixtures/provider-startup-dialogs.js";
import { frames } from "../fixtures/compact-trust.js";

class FixtureRuntime implements SessionRuntime {
  readonly pid = 4242;
  readonly writes: Buffer[] = [];
  private replay = "";
  private readonly outputs = new Set<(data: Buffer) => void>();
  private readonly exits = new Set<(code: number) => void>();
  write(data: Buffer) { this.writes.push(Buffer.from(data)); }
  resize() {}
  snapshot() { return Buffer.from(this.replay); }
  kill() { this.exit(0); }
  onOutput(listener: (data: Buffer) => void) { this.outputs.add(listener); return () => { this.outputs.delete(listener); }; }
  onExit(listener: (code: number) => void) { this.exits.add(listener); return () => { this.exits.delete(listener); }; }
  emit(text: string) { this.replay += text; for (const listener of this.outputs) listener(Buffer.from(text)); }
  exit(code: number) { for (const listener of this.exits) listener(code); }
}

/** Synthetic native observations, with the real durable commit/dedupe/ledger implementation. */
class FixtureTranscripts extends ThreadTranscriptStore {
  readonly native = new Map<string, ObservedWorkerTurn[]>();
  complete(sessionId: string, text: string) {
    const turns = this.native.get(sessionId) ?? [];
    turns.push({ providerTurnId: randomUUID(), providerOccurredAt: new Date().toISOString(), text, transport: "provider-native" });
    this.native.set(sessionId, turns);
  }
  override async observeProviderTurns(input: CaptureWorkerTurns): Promise<WorkerTurnObservation> {
    if (input.provider === "antigravity" || input.provider === "grok") return super.observeProviderTurns(input);
    const ledger = await this.readCompletionLedger(input.sessionId);
    return { sessionId: input.sessionId, provider: input.provider, turnNumber: input.turnNumber,
      turns: (this.native.get(input.sessionId) ?? []).slice(ledger.completedTurns) };
  }
}

const cleanups: Array<() => Promise<void>> = [];
afterEach(async () => { for (const cleanup of cleanups.splice(0).reverse()) await cleanup(); });
const READY = {
  claude: "\u001b[2J❯ \n⏵⏵ auto mode on (shift+tab to cycle)\n",
  codex: "\u001b[2J› Ask Codex to do anything\n? for shortcuts 100% context left\n",
};

async function harness(creator: "claude" | "codex", prefix = "cyberdeck-first-instruction-", pendingDialog = false) {
  const directory = await realpath(await mkdtemp(join(tmpdir(), prefix)));
  const managed = { directory: join(directory, "launch"), stateDirectory: directory,
    mcp: { nodePath: "/fixture/node", cliPath: "/fixture/cli.js" }, sourceEnvironment: { HOME: directory } };
  const transcripts = new FixtureTranscripts(directory, {
    claudeProjectsDirectory: join(directory, "native-claude"), codexSessionsDirectory: join(directory, "native-codex"),
  });
  const handles: Array<{ handle: FixtureRuntime; spec: ProviderLaunchSpec }> = [];
  const order: string[] = [];
  const sessionStore = new SessionStore(directory);
  const registryOptions: SessionRegistryOptions = {
    config: BrokerRuntimeConfigSchema.parse({}), workerTurnObservation: new WorkerTurnObservationAdapter(),
    adapters: {
      // Model an already-running session parked at trust, before any ready composer or brief.
      // Dedicated launch tests exercise the real adapter's independent Auto admission check.
      claude: pendingDialog ? {
        id: "claude",
        buildLaunchSpec: (session) => ({ executable: "trust-fixture", args: [], cwd: session.cwd, env: {} }),
        buildResumeSpec: (session) => ({ executable: "trust-fixture", args: [], cwd: session.cwd, env: {} }),
      } : new ClaudeProviderAdapter({ directory: join(directory, "launch") }),
      antigravity: new AntigravityProviderAdapter({ ...managed, settingsPath: join(directory, "fixture-settings.json") }),
      grok: new GrokProviderAdapter(managed),
      cursor: { id: "cursor", buildLaunchSpec: (session) => ({ executable: "fixture", args: [], cwd: session.cwd, env: {} }),
        buildResumeSpec: (session) => ({ executable: "fixture", args: [], cwd: session.cwd, env: {} }) },
      codex: new CodexProviderAdapter({ nativeSessionId: randomUUID(), resolveDeveloperInstructions: async () => undefined, runCommand: async () => '{"status":"connected"}' }) },
    sessionRuntimeFactory: (spec) => {
      order.push("spawn");
      const handle = new FixtureRuntime();
      if (spec.executable === "claude") handle.emit(READY.claude);
      handles.push({ handle, spec });
      return handle;
    },
    transcripts, store: sessionStore, validateCwd: async () => undefined, journal: { append: async () => undefined },
  };
  const registry = new SessionRegistry(registryOptions);
  const bindings = new OrchestratorStore(directory);
  const manager = new OrchestratorManager(registry, bindings, undefined, undefined, async provider =>
    fallbackWorkerCapabilities("first-instruction fixture", provider === "grok" ? "grok" : "codex").map((capability) => ({
      ...capability, source: "provider-query" as const, observedAt: new Date().toISOString(),
      models: provider === "grok" ? ["grok-fixture"] : provider === "codex" ? ["gpt-6.1-sol"]
        : provider === "cursor" ? ["claude-opus-5-thinking-high"] : capability.models,
      modelEfforts: { "gpt-6.1-sol": ["high"] },
    })));
  const actor = await manager.create({ provider: creator, model: creator === "claude" ? "fable" : "gpt-6.1-sol", cwd: directory, scope: "fleet" });
  order.length = 0;
  const store = new InstructionStore(directory);
  const queue = new InstructionQueue(registry, bindings, store);
  queue.start();
  const service = new OrchestratorPeerService({ registry, bindings, manager,
    instructions: { list: (id) => queue.list(id), flush: (id) => queue.flush(id), prepareLaunch: async (input) => {
      const record = await queue.prepareLaunch(input); order.push("receipt"); return record;
    } },
  });
  cleanups.push(async () => {
    for (const record of registry.list()) {
      await registry.stop(record.id);
      await vi.waitFor(() => expect(registry.get(record.id).exitCode).not.toBeNull());
      await queue.flush(record.id);
    }
    queue.stop(); await rm(directory, { recursive: true, force: true, maxRetries: 3 });
  });
  const create = (provider: "claude" | "codex" | "cursor" | "antigravity" | "grok", brief = "Read the handoff. Reply FIRST_ACK once.") => service.create({
    actorSessionId: actor.session.id, provider, model: { claude: "fable", cursor: "claude-opus-5-thinking-high",
      codex: "gpt-6.1-sol", antigravity: "gemini-4-neon-high", grok: "grok-fixture" }[provider],
    ...(provider === "cursor" || provider === "grok" ? {} : { effort: "high" as const }),
    cwd: directory, reason: "first instruction regression", brief, mutationId: "first-instruction",
    approval: { kind: "per-create", quote: "Run the first-instruction regression", channel: "terminal" },
  });
  const restart = async (sessionId: string, recoveredTranscripts = transcripts) => {
    queue.stop();
    const recovered = new SessionRegistry({ ...registryOptions, transcripts: recoveredTranscripts, recoveredSessions: [registry.get(sessionId), registry.get(actor.session.id)] });
    await recovered.ready();
    const recoveredQueue = new InstructionQueue(recovered, bindings, new InstructionStore(directory));
    recoveredQueue.start();
    await recoveredQueue.recoverLaunchInstructions(async (id) => ({
      canonicalTurns: (await recoveredTranscripts.readCompletionLedger(id)).canonicalTurns,
      pending: recovered.initialInstructionRecoveryFailure(id),
    }));
    cleanups.push(async () => {
      await recovered.stop(sessionId);
      await recoveredQueue.flush(sessionId);
      recoveredQueue.stop();
    });
    return { registry: recovered, queue: recoveredQueue };
  };
  return { directory, registry, transcripts, handles, queue, store, bindings, manager, service, actor, order, create, restart };
}

describe("peer first-instruction lifecycle", () => {
  it.each(["antigravity", "grok"] as const)("settles %s from its own delayed private answer and replays without another write", async provider => {
    const h = await harness("claude");
    const brief = "Reply exactly READY ⛵";
    const created = await h.create(provider, brief);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const sessionId = created.sessionId;
    const record = h.registry.get(sessionId);
    const instructionId = record.initialInstructionId;
    const { handle, spec } = h.handles[1]!;
    expect(created.brief).toMatchObject({ delivery: "rendered", expectedTurn: 1, instructionId });
    expect(spec.args.filter(arg => arg === brief)).toHaveLength(1);
    expect(h.order).toEqual(["receipt", "spawn"]);
    handle.emit(provider === "grok" ? "\x1b[2J\x1b[HGrok Build working\n" : "Reply exactly READY ⛵\r\nGenerating…\r\nREA");
    handle.emit(provider === "grok" ? "\x1b[2J\x1b[HGrok Build response\n  READY ⛵\nGrok> " : "\r⠹ Running hooks\x1b[2KDY ⛵\r\n");
    const input = { ...nativeTurnIdentity(record), turnNumber: 1, fallbackText: "READY ⛵", allowFallback: true };
    expect(await h.transcripts.observeProviderTurns(input)).toMatchObject({ turns: [], nativeFallbackAllowed: false });
    const { orchestratorGeneration, ...legacy } = input;
    expect(orchestratorGeneration).toBe(1);
    expect(await h.transcripts.observeProviderTurns(legacy)).toMatchObject({ turns: [], nativeFallbackAllowed: false });
    expect(h.registry.workerTruth(sessionId)).toMatchObject({ completedTurns: 0, pendingInstructions: 1 });
    const nativeSessionId = randomUUID();
    if (provider === "grok") {
      const config: GrokConfig = JSON.parse(await readFile(spec.args[1]!, "utf8"));
      expect(config).toMatchObject({ generation: 1, kind: "orchestrator", initialInstructionId: instructionId });
      await publishBinding(config, nativeSessionId);
      const publish = await grokTurnWriter(config, nativeSessionId, false);
      await publish!("READY ⛵", brief);
    } else {
      const hooks = JSON.parse(await readFile(join(h.directory, "launch", sessionId, "antigravity-mcp/host/.agents/hooks.json"), "utf8")).cyberdeck;
      const logs = join(h.directory, ".gemini/antigravity-cli/brain", nativeSessionId, ".system_generated/logs");
      await mkdir(logs, { recursive: true });
      const transcriptPath = join(logs, "transcript_full.jsonl");
      const stdout = vi.fn();
      const hook = (event: string) => runNoticeHookEntry({ argv: hooks[event][0].command.split(" ").slice(2), stdout,
        stdin: async () => JSON.stringify({ hookEventName: event, conversationId: nativeSessionId, rootConversationId: nativeSessionId,
          transcriptPath, cwd: h.directory, lastUserInput: brief, fullyIdle: true, terminationReason: "NO_TOOL_CALL" }) });
      vi.stubEnv("HOME", h.directory);
      try {
        await hook("SessionStart");
        await hook("PreInvocation");
        const stop = hook("Stop");
        await new Promise(resolve => setTimeout(resolve, 50));
        await writeFile(transcriptPath, [
          { step_index: 0, type: "USER_INPUT", source: "USER_EXPLICIT", status: "DONE", content: "<USER_REQUEST>\n" + brief + "\n</USER_REQUEST>" },
          { step_index: 1, type: "PLANNER_RESPONSE", source: "MODEL", status: "DONE", content: "READY ⛵" },
        ].map(v => JSON.stringify(v) + "\n").join(""));
        await stop;
        const path = join(h.directory, "threads", "antigravity-results", sessionId, "1.json");
        const proof = await readFile(path, "utf8");
        expect(JSON.parse(proof)).toMatchObject({ provider, generation: 1, instructionId, nativeSessionId, turn: 1 });
        expect(proof).not.toContain(brief);
        await hook("Stop");
        expect(await readFile(path, "utf8")).toEqual(proof);
        expect(stdout).not.toHaveBeenCalled();
      } finally { vi.unstubAllEnvs(); }
    }
    await vi.waitFor(async () => expect((await h.queue.list(sessionId))[0]?.status).toBe("completed"), { timeout: 7_000 });
    expect(h.registry.workerTruth(sessionId)).toMatchObject({ completedTurns: 1, canonicalTurns: 1, pendingInstructions: 0 });
    expect((await h.transcripts.readCompletionLedger(sessionId)).turns).toMatchObject([{ text: "READY ⛵", data: {
      provider, nativeSessionId, turnNumber: 1, instructionId, generation: 1, transport: "provider-native" } }]);
    expect(await h.create(provider, "Must never be sent")).toMatchObject({ sessionId, retrieval: "replay",
      brief: { delivery: "completed", instructionId } });
    const reopened = new ThreadTranscriptStore(h.directory);
    expect(await recoverInitialInstruction(record, reopened)).toEqual({ completed: true });
    const ledger = await reopened.readCompletionLedger(sessionId);
    expect(ledger.turns).toHaveLength(1);
    const original = (await h.store.list(sessionId))[0]!;
    await h.store.put({ ...original, status: "rendered", submittedAt: undefined, completedAt: undefined });
    const restored = new InstructionQueue(h.registry, h.bindings, new InstructionStore(h.directory));
    for (const change of [{ provider: "codex" }, { generation: 2 }, { instructionId: randomUUID() },
      { transport: "terminal-replay-fallback" }, { turnNumber: 2 }]) {
      const other = { ...ledger, turns: ledger.turns.map(t => ({ ...t, data: { ...t.data, ...change } })) };
      await restored.recoverLaunchInstructions(async () => ({ ledger: other, canonicalTurns: 1 }));
      expect((await restored.list(sessionId))[0]).toMatchObject({ status: "rendered", holdReason: "native-recovery-unavailable" });
    }
    await restored.recoverLaunchInstructions(async () => ({ ledger, canonicalTurns: 1 }));
    expect((await restored.list(sessionId))[0]).toMatchObject({ status: "completed", id: instructionId });
    expect(h.handles).toHaveLength(2);
    expect(handle.writes).toEqual([]);
  }, 15_000);

  it.each(["claude", "codex"] as const)("rechecks %s compact trust across redraws, revocation and retries", async provider => {
    const h = await harness("codex", undefined, true);
    const created = await h.create(provider);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const { handle } = h.handles[1]!;
    expect(handle.writes).toHaveLength(0);
    const id = created.sessionId;
    const paint = (index: 0 | 1, cwd = h.directory) =>
      handle.emit("\x1b[2J\x1b[H" + frames[provider][index].replace("/repo/work tree", cwd));
    paint(0, "/private/tmp");
    expect(h.registry.workerTruth(id).modal?.answers).toEqual([]);
    paint(0);
    const first = h.registry.workerTruth(id);
    expect(first).toMatchObject({ state: "blocked-modal", modalOpen: true, composerOccupied: false, completedTurns: 0 });
    expect(first.modal?.answers[0]?.id).toBe("trust");
    const wait = await h.registry.waitForWorkerResults([{ sessionId: id, completionTarget: 1 }], 0);
    expect(wait.results[0]).toMatchObject({ status: "needs-input", truth: { modal: first.modal } });
    let granted = false;
    const policy = new ModalAnswerPolicy({ grants: { allowsRoot: async () => granted }, trustRoot: async () => h.directory,
      probe: { gitCommonDirectory: async () => h.directory + "/.git", primaryWorktree: async () => h.directory },
      canonicalize: async path => path });
    let onAudit = () => {};
    const deps = { registry: h.registry, bindings: h.bindings, policy, audit: { append: async () => onAudit() } };
    const input = { actorSessionId: h.actor.session.id, targetSessionId: id, answer: "trust", reason: "startup",
      fingerprint: first.modal!.fingerprint };
    expect((await answerOrchestratorModal(input, deps)).code).toBe("MODAL_POLICY_DENIED");
    granted = true;
    onAudit = () => { granted = false; };
    expect((await answerOrchestratorModal(input, deps)).code).toBe("MODAL_POLICY_DENIED");
    granted = true;
    onAudit = () => paint(1);
    expect((await answerOrchestratorModal(input, deps)).code).toBe("MODAL_MISMATCH");
    expect(handle.writes).toEqual([]);
    onAudit = () => {};
    input.fingerprint = h.registry.workerTruth(id).modal!.fingerprint;
    expect((await answerOrchestratorModal(input, deps)).code).toBe("PRESSED");
    expect((await answerOrchestratorModal(input, deps)).code).toBe("MODAL_UNRECOGNIZED");
    expect(handle.writes.map(bytes => bytes.toString())).toEqual([provider === "claude" ? "\r" : "k\r"]);
    expect(h.registry.workerTruth(id).completedTurns).toBe(0);
  });
  it.each([CLAUDE_TRUST_WARNED, CLAUDE_TRUST_BACKSTOP,
    CLAUDE_TRUST_WARNED.replace("Bash(npm run *)", "Bash(echo Enter to confirm; Would you like to proceed?)"),
    CLAUDE_TRUST_BACKSTOP.replace("Bash(npm run *)", "Bash(echo Enter to confirm; Would you like to proceed?)"),
  ])("never enables Claude's folder permissions through plan wording in its path or warning", async (fixture) => {
    const h = await harness("codex", "Would you like to proceed?-", true); const created = await h.create("claude");
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const handle = h.handles[1]!.handle;
    expect(handle.writes).toHaveLength(0);
    handle.emit(fixture.replace("/Users/op/repos/api/worktrees/fix-races", h.directory));
    const modal = h.registry.workerTruth(created.sessionId).modal!;
    expect(modal.kind).toBe("workspace-trust");
    const policy = new ModalAnswerPolicy({ grants: { allowsRoot: async () => true },
      probe: { gitCommonDirectory: async () => `${h.directory}/.git`, primaryWorktree: async () => h.directory }, canonicalize: async (path) => path });
    const deps = { registry: h.registry, bindings: h.bindings, policy, audit: { append: async () => undefined } };
    const input = { actorSessionId: h.actor.session.id, targetSessionId: created.sessionId,
      fingerprint: modal.fingerprint, answer: "proceed-manual", reason: "Regression: no permission approval through workspace text" };
    expect(await answerOrchestratorModal(input, deps)).toMatchObject({ code: "MODAL_ANSWER_UNSUPPORTED" });
    expect(handle.writes).toEqual([]);
    expect(await answerOrchestratorModal({ ...input, answer: modal.answers[0]!.id }, deps)).toMatchObject({ code: "PRESSED" });
    expect(handle.writes.map((bytes) => bytes.toString())).toEqual(["1"]);
  });

  it.each(["claude", "codex"] as const)("retries unresolved %s launch evidence before resuming without discarding its receipt", async (provider) => {
    const h = await harness("codex"); const created = await h.create(provider);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const recoveredTranscripts = new FixtureTranscripts(h.directory);
    recoveredTranscripts.complete(created.sessionId, "FIRST_ACK");
    const nativeRead = vi.spyOn(recoveredTranscripts, "observeProviderTurns")
      .mockRejectedValueOnce(new Error("Transcript changed during read"))
      .mockRejectedValueOnce(new Error("Transcript still changing"));
    const restarted = await h.restart(created.sessionId, recoveredTranscripts);
    await expect(restarted.registry.resume(created.sessionId)).rejects.toMatchObject({ code: "SESSION_RESUME_UNAVAILABLE" });
    await restarted.queue.flush(created.sessionId);
    expect((await restarted.queue.list(created.sessionId))[0]).toMatchObject({ status: "rendered", holdReason: "native-recovery-unavailable" });
    expect(h.handles).toHaveLength(2);
    await restarted.registry.resume(created.sessionId);
    await vi.waitFor(async () => expect((await restarted.queue.list(created.sessionId))[0]?.status).toBe("completed"));
    expect(restarted.registry.initialInstructionRecoveryFailure(created.sessionId)).toBeUndefined();
    expect(nativeRead).toHaveBeenCalledTimes(3);
    expect((await recoveredTranscripts.readCompletionLedger(created.sessionId)).canonicalTurns).toBe(1);
    expect(h.handles.at(-1)!.spec.args).not.toContain("Read the handoff. Reply FIRST_ACK once.");
    expect(h.handles.at(-1)!.handle.writes).toEqual([]);
  });

  it.each(["claude", "codex"] as const)("contains a %s native-read recovery failure and retries without resending the brief", async (provider) => {
    const h = await harness("codex"); const created = await h.create(provider);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const recoveredTranscripts = new FixtureTranscripts(h.directory);
    recoveredTranscripts.complete(created.sessionId, "FIRST_ACK");
    vi.spyOn(recoveredTranscripts, "observeProviderTurns").mockRejectedValueOnce(new Error("Transcript changed during read"));
    const first = await h.restart(created.sessionId, recoveredTranscripts);
    expect(first.registry.get(h.actor.session.id).id).toBe(h.actor.session.id);
    expect(first.registry.initialInstructionRecoveryFailure(created.sessionId)).toContain("without resending the brief");
    await first.queue.flush(created.sessionId);
    expect((await first.queue.list(created.sessionId))[0]).toMatchObject({ status: "rendered", holdReason: "native-recovery-unavailable" });
    first.queue.stop();
    const retried = await h.restart(created.sessionId, recoveredTranscripts);
    expect(retried.registry.initialInstructionRecoveryFailure(created.sessionId)).toBeUndefined();
    expect((await retried.queue.list(created.sessionId))[0]?.status).toBe("completed");
    expect(h.handles).toHaveLength(2);
    expect(h.handles[1]!.handle.writes).toHaveLength(provider === "claude" ? 1 : 0);
  });

  it.each(["claude", "codex"] as const)("keeps a completed %s brief completed across broker recovery, resume, and stop", async (provider) => {
    const h = await harness("codex"); const created = await h.create(provider);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    h.transcripts.complete(created.sessionId, "FIRST_ACK");
    h.handles[1]!.handle.emit(READY[provider]);
    await vi.waitFor(async () => expect((await h.queue.list(created.sessionId))[0]?.status).toBe("completed"), { timeout: 4_000 });
    const restarted = await h.restart(created.sessionId);
    await restarted.registry.resume(created.sessionId);
    h.handles.at(-1)!.handle.emit(READY[provider]);
    await restarted.registry.stop(created.sessionId);
    await vi.waitFor(() => expect(restarted.registry.get(created.sessionId).exitCode).toBe(0));
    await restarted.queue.flush(created.sessionId);
    expect((await restarted.queue.list(created.sessionId))[0]?.status).toBe("completed");
    expect(h.handles.at(-1)!.spec.args).not.toContain("Read the handoff. Reply FIRST_ACK once.");
    expect(h.handles.at(-1)!.handle.writes).toEqual([]);
  });

  it.each(["claude", "codex"] as const)("recovers a persisted native %s first turn from before the broker committed it", async (provider) => {
    const h = await harness("codex"); const created = await h.create(provider);
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const recoveredTranscripts = new FixtureTranscripts(h.directory);
    recoveredTranscripts.complete(created.sessionId, "FIRST_ACK");
    expect((await recoveredTranscripts.readCompletionLedger(created.sessionId)).canonicalTurns).toBe(0);
    const nativeRead = vi.spyOn(recoveredTranscripts, "observeProviderTurns");
    const restarted = await h.restart(created.sessionId, recoveredTranscripts);
    expect(nativeRead).toHaveBeenCalledWith(expect.objectContaining({ sessionId: created.sessionId, allowFallback: false }));
    expect((await recoveredTranscripts.readCompletionLedger(created.sessionId)).canonicalTurns).toBe(1);
    expect((await restarted.queue.list(created.sessionId))[0]?.status).toBe("completed");
    expect(h.handles).toHaveLength(2);
    expect(h.handles[1]!.handle.writes).toHaveLength(provider === "claude" ? 1 : 0);
  });

  it("keeps Cursor on verified queue delivery without a native transcript requirement", async () => {
    const h = await harness("codex"); const created = await h.create("cursor");
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    const { handle, spec } = h.handles[1]!;
    expect(spec.args).not.toContain("Read the handoff. Reply FIRST_ACK once.");
    expect((await h.store.list(created.sessionId))[0]).toMatchObject({ launch: false, status: "queued", holdReason: "provider-starting" });
    expect(handle.writes).toEqual([]);
    handle.emit("\u001b[2J→ Add a follow-up\n");
    await vi.waitFor(async () => expect((await h.store.list(created.sessionId))[0]).toMatchObject({ status: "rendered", expectedTurn: 1 }));
    expect(handle.writes).toHaveLength(1);
    handle.emit("\u001b]0;⠹ Working\u0007\u001b[2JComposing\nctrl+c to stop\n");
    handle.emit("\u001b]0;Ready\u0007\u001b[2JFIRST_ACK\n→ Add a follow-up\n");
    await vi.waitFor(async () => expect((await h.store.list(created.sessionId))[0]?.status).toBe("completed"));
    expect(h.registry.workerTruth(created.sessionId).canonicalTurns).toBe(0);
  });
  it.each([ ["claude", "claude"], ["claude", "codex"], ["codex", "claude"], ["codex", "codex"] ] as const)(
    "%s to %s persists a native first brief, orders early follow-ups, and replays the receipt", async (creator, provider) => {
      const h = await harness(creator);
      const created = await h.create(provider);
      if (created.outcome !== "CREATED") throw new Error(created.reason);
      expect(created.brief).toMatchObject({ delivery: "rendered", expectedTurn: 1 });
      expect(h.order).toEqual(["receipt", "spawn"]);
      const { handle, spec } = h.handles[1]!;
      const brief = "Read the handoff. Reply FIRST_ACK once.";
      if (provider === "claude") {
        expect(spec.args).not.toContain(brief);
        expect(handle.writes).toHaveLength(1);
        expect(handle.writes.shift()!.toString()).toBe("\u001b[200~" + brief + "\u001b[201~\u001b[13u");
      } else {
        expect(spec.args.filter((arg) => arg === brief)).toHaveLength(1);
        expect(handle.writes).toEqual([]);
      }
      const receipt = (await new InstructionStore(h.directory).list(created.sessionId))[0]!;
      expect(receipt).toMatchObject({ launch: true, expectedTurn: 1, status: "rendered" });
      handle.emit(READY[provider]);
      const early = await h.queue.enqueue({ actorSessionId: h.actor.session.id, targetSessionId: created.sessionId, message: "Then reply SECOND_ACK." });
      expect(early).toMatchObject({ status: "queued", holdReason: "launch-pending" });
      expect(handle.writes).toEqual([]);
      // Startup repaints, including a superficially ready composer, cannot complete the brief.
      handle.emit("\u001b]0;⠹ Startup\u0007\u001b[2JWorking\nesc to interrupt\n");
      handle.emit(READY[provider]);
      await new Promise((resolve) => setTimeout(resolve, 250));
      expect(h.registry.workerTruth(created.sessionId).completedTurns).toBe(0);
      h.transcripts.complete(created.sessionId, "FIRST_ACK");
      handle.emit(READY[provider]);
      await vi.waitFor(async () => expect((await h.queue.list(created.sessionId))[0]?.status).toBe("completed"), { timeout: 4_000 });
      await vi.waitFor(async () => expect((await h.queue.list(created.sessionId))[1]).toMatchObject({ status: "rendered", expectedTurn: 2 }), { timeout: 4_000 });
      expect(h.registry.workerTruth(created.sessionId).canonicalTurns).toBe(1);
      expect(handle.writes).toHaveLength(1);
      expect(handle.writes[0]!.toString()).toContain("Then reply SECOND_ACK.");
      const replay = await h.create(provider, "A retry must never replace the original brief.");
      expect(replay).toMatchObject({ outcome: "CREATED", sessionId: created.sessionId, retrieval: "replay", brief: { delivery: "completed" } });
      expect(h.handles).toHaveLength(2);
      expect(handle.writes).toHaveLength(1);
      // Simulate a crash between the durable native receipt and the queue's completion update.
      await h.store.put({ ...(await h.store.list(created.sessionId))[0]!, status: "rendered", submittedAt: undefined, completedAt: undefined });
      const restartedQueue = new InstructionQueue(h.registry, h.bindings, new InstructionStore(h.directory));
      await restartedQueue.recoverLaunchInstructions(async (id) => (await h.transcripts.readCompletionLedger(id)).canonicalTurns);
      const restartedService = new OrchestratorPeerService({ registry: h.registry, bindings: new OrchestratorStore(h.directory), manager: h.manager, instructions: restartedQueue });
      expect(await restartedService.create({ actorSessionId: h.actor.session.id, provider, model: provider === "claude" ? "fable" : "gpt-6.1-sol",
        cwd: h.directory, reason: "restart retry", mutationId: "first-instruction" })).toMatchObject({
        outcome: "CREATED", sessionId: created.sessionId, retrieval: "replay", brief: { delivery: "completed", instructionId: receipt.id },
      });
      expect(handle.writes).toHaveLength(1);
    },
  );

  it("records a clean exit before consumption as a startup exit, with an undelivered brief", async () => {
    const h = await harness("claude"); const created = await h.create("codex");
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    h.handles[1]!.handle.exit(0);
    await vi.waitFor(async () => expect((await h.queue.list(created.sessionId))[0]?.status).toBe("undelivered"));
    expect(h.registry.get(created.sessionId)).toMatchObject({ exitCode: 0, executionState: "exited", attentionState: "failed", termination: { kind: "startup-exit" } });
    expect(h.registry.workerTruth(created.sessionId)).toMatchObject({ canonicalTurns: 0, completedTurns: 0, detail: expect.stringContaining("before its first canonical turn") });
    expect(await h.create("codex")).toMatchObject({ outcome: "CREATED", retrieval: "replay", brief: { delivery: "failed" } });
    expect(h.handles).toHaveLength(2);
  });

  it("captures an already finished native first turn when the provider exits before its next poll", async () => {
    const h = await harness("codex"); const created = await h.create("codex");
    if (created.outcome !== "CREATED") throw new Error(created.reason);
    h.transcripts.complete(created.sessionId, "FIRST_ACK");
    h.handles[1]!.handle.exit(0);
    await vi.waitFor(async () => expect((await h.queue.list(created.sessionId))[0]?.status).toBe("completed"));
    await vi.waitFor(() => expect(h.registry.get(created.sessionId).exitCode).toBe(0));
    expect(h.registry.get(created.sessionId).termination).toBeUndefined();
    expect(h.registry.workerTruth(created.sessionId).canonicalTurns).toBe(1);
  });
});
