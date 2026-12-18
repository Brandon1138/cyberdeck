import { hostProcessGroupAbsent } from "../runtime/host-process-retirement.js";
import { probeLegacyCodexRetirement } from "../runtime/legacy-codex-retirement.js";
import { composeProductionStrigoi } from "./strigoi-production.js";
import { composeStrigoiEvidence } from "../persistence/strigoi-evidence-runtime.js";
import { composeOrchestratorMutationServices } from "./orchestrator-mutation-services.js";
import { StrigoiAdmission } from "../orchestration/strigoi-admission.js";
import { ContainerNativeSource } from "../runtime/activity/container-native-source.js";
import { TurnNativeCapture } from "../runtime/activity/turn-native-capture.js";
import { ExecutionTranscriptStore } from "../persistence/execution-transcript-store.js";
import { brokerExecutionRuntime } from "../runtime/execution/broker-execution-runtime.js";
import { SentrySink } from "../observability/sentry-sink.js";
import { withActivitySink, type ActivitySinkPort } from "../orchestration/activity-sink.js";
import { openActivityRecorder } from "../persistence/agent-activity-store.js";
import { activityInstructionStore } from "../orchestration/activity-instruction-store.js";
import { enforceJobExecutionPolicy } from "../orchestration/job-execution-policy.js";
import type { WorkerExecutionPolicy } from "../domain/worker-execution.js";
import { randomUUID } from "node:crypto";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ControlPlaneRuntime } from "../control-plane/runtime.js";
import type { WorktreeLeaseManager } from "../control-plane/worktree-lease-manager.js";
import { ArtifactStore } from "../persistence/artifact-store.js";
import { JobStore } from "../persistence/job-store.js";
import { LeaseStore } from "../persistence/lease-store.js";
import { AppServerJobDispatchAdapter } from "../app-server/dispatch-adapter.js";
import type { JobDispatchAdapter } from "../domain/dispatch.js";
import type { BrokerEvent } from "../domain/events.js";
import { appStateDirectory, brokerSocketPath } from "../paths.js";
import { AntigravityJobDispatchAdapter } from "../providers/antigravity/dispatch-adapter.js";
import { AntigravityProviderAdapter } from "../providers/antigravity/session-adapter.js";
import { ClaudeProviderAdapter } from "../providers/claude.js";
import { ClaudeJobDispatchAdapter } from "../providers/claude/dispatch-adapter.js";
import { ClaudeWorkspaceTrust } from "../providers/claude/workspace-trust.js";
import { CodexProviderAdapter } from "../providers/codex.js";
import { CodexWorkspaceTrust } from "../providers/codex/workspace-trust.js";
import { CodexOrchestratorHome } from "../providers/codex/orchestrator-home.js";
import { CursorJobDispatchAdapter } from "../providers/cursor/dispatch-adapter.js";
import { CursorProviderAdapter } from "../providers/cursor/session-adapter.js";
import { captureScoutWorkspaceStateHash } from "../providers/cursor/workspace-state.js";
import { jobLaunchEnvironment } from "../providers/launch-environment.js";
import { applyWorkerMode } from "../providers/worker-mode.js";
import { createSessionRuntime } from "../runtime/session-runtime-adapter.js";
import { WorkerTurnObservationAdapter } from "../runtime/worker-turn-observation-adapter.js";
import { Journal } from "../persistence/journal.js";
import { callNvim } from "../nvim/bridge.js";
import { worktreeChanges, gitOutputIn } from "../nvim/worktree-changes.js";
import { NvimBindingService } from "./nvim-binding-service.js";
import { BrokerServer } from "./server.js";
import { FleetProjectService } from "./fleet-project-service.js";
import { SessionRegistry } from "./session-registry.js";
import { initialInstructionReceipt } from "../orchestration/session/recover-initial-instruction.js";
import { pruneLegacyTranscript } from "../persistence/thread-transcript-store.js";
import { ClaudeConversationBindingStore } from "../persistence/claude-conversation-bindings.js";
import { CodexConversationBindingStore } from "../persistence/codex-conversation-bindings.js";
import { CodexNativeAgentSources } from "../persistence/codex-native-agent-sources.js";
import { SessionStore } from "../persistence/session-store.js";
import { FleetPreferenceStore } from "../persistence/fleet-preference-store.js";
import { FleetDetachStore } from "../persistence/fleet-detach-store.js";
import { WorkerPreferenceStore } from "../persistence/worker-preference-store.js";
import { ProviderPermissionPreferenceStore } from "../persistence/provider-permission-preference-store.js";
import { tryAcquireFileLock } from "../persistence/journal-exclusivity.js";
import { OrchestratorManager } from "../orchestration/orchestrator-manager.js";
import { OrchestratorControllerDirectory } from "../orchestration/orchestrator-controller-directory.js";
import { OrchestratorSessionLiveness } from "../orchestration/orchestrator-session-liveness.js";
import { AgentControlService } from "../orchestration/agent-control-service.js";
import { GitWorkspaceProbe } from "../orchestration/git-workspace-probe.js";
import { GitWorktreeProvisioner } from "../orchestration/git-worktree-provisioner.js";
import { WorkerCapabilityCatalog } from "../orchestration/worker-capability-catalog.js";
import { CodexOrchestratorModelProbe } from "../providers/codex-orchestrator-model-probe.js";
import { OrchestratorModelProbe } from "../providers/orchestrator-model-probe.js";
import { InstructionQueue } from "../orchestration/instruction-queue.js";
import { LocalWorkerControlService } from "../orchestration/local-worker-control-service.js";
import { WorkerBudgetEnforcer } from "./worker-budget-enforcer.js";
import { WorkerHandoffService } from "../orchestration/worker-handoff-service.js";
import { activityCoordinationStore } from "../orchestration/activity-coordination-store.js";
import { loadBrokerRuntimeConfig } from "../runtime-config.js";
import { retainStartupThreads } from "../orchestration/startup-thread-retention.js";
import { ScoutReportStore } from "../persistence/scout-report-store.js";
import { ScoutEgressGrantStore } from "../persistence/scout-egress-grant-store.js";
import { ModalAnswerGrantStore } from "../persistence/modal-answer-grant-store.js";
import { ModalAnswerPolicy } from "../orchestration/modal-answer-policy.js";
import { WorkerCoordinationRuntime } from "../persistence/worker-coordination-runtime.js";
import { WorkerEventChannel } from "./worker-event-channel.js";
import { BrokerWorkerLeaseCredentialCustodian } from "./worker-lease-credential-custodian.js";
import { ObservedWorkerCoordinationService } from "./observed-worker-coordination.js";
import { composeOrchestratorNotificationFeed } from "./orchestrator-notification-feed.js";
import { observeInstructionRepository } from "../orchestration/observed-instruction-repository.js";
import { OrchestratorNotificationStore } from "../persistence/orchestrator-notification-store.js";
import { createOrchestratorAttention } from "../persistence/orchestrator-attention-runtime.js";
import { OrchestratorNoticeFiles } from "../persistence/orchestrator-notice-files.js";
import { detachCockpit, launchCockpit, preflightCockpit } from "../tmux/cockpit.js";
import { openCheckoutInNvim, openWorktreeInNvim, selectSession, worktreeSubject } from "../nvim/open-worktree.js";
import { createFleetNvimLayoutHooks, rebalanceNvimLayoutFromHook } from "../nvim/layout-hook.js";
import { openInteractiveShell } from "../tmux/interactive-shell.js";
import { runShellCommand } from "../runtime/shell-command.js";
import { runClaudeTranscriptRebind } from "../providers/claude/transcript-hook.js";
import type { CliToolkit } from "../cli/toolkit.js";
import type { FleetRuntimeDeps } from "../client/fleet/deps.js";
function brokerEvent(type: "broker.started" | "broker.shutdown", data: Record<string, unknown>): BrokerEvent {
  return {
    id: randomUUID(),
    type,
    occurredAt: new Date().toISOString(),
    data,
  };
}
export function createFleetRuntimeDeps(
  stateDirectory = appStateDirectory,
): FleetRuntimeDeps {
  return {
    permissionPreferences: new ProviderPermissionPreferenceStore(stateDirectory),
    runShellCommand,
  };
}

export function createCliToolkit(): CliToolkit {
  return {
    runBroker,
    preflightCockpit,
    launchCockpit,
    detachCockpit,
    selectSession,
    worktreeSubject,
    openWorktreeInNvim,
    openCheckoutInNvim,
    createFleetNvimLayoutHooks,
    rebalanceNvimLayoutFromHook,
    openInteractiveShell,
    pruneLegacyTranscript,
    rebindClaudeTranscript: ({ sessionId, stateDirectory, payload }) =>
      runClaudeTranscriptRebind({
        sessionId,
        payload,
        store: new ClaudeConversationBindingStore(stateDirectory),
      }),
  };
}

/**
 * The neutral backend composition for the job plane: one dispatch adapter per canonical provider id,
 * each selected only when a request names it explicitly. Registration order carries no ranking,
 * priority, or preference, and nothing here routes, substitutes, or falls back between providers.
 * The Agent B adapter implementations are consumed as-is through the frozen dispatch port.
 */
export function composeJobDispatchAdapters(context: {
  leases: WorktreeLeaseManager;
  artifacts: ArtifactStore;
  executionPolicy?: WorkerExecutionPolicy | undefined;
}): JobDispatchAdapter[] {
  return [
    new AppServerJobDispatchAdapter({
      leaseManager: context.leases,
      artifactStore: context.artifacts,
      launchEnvironment: jobLaunchEnvironment,
      workerMode: applyWorkerMode,
    }),
    new ClaudeJobDispatchAdapter(),
    new CursorJobDispatchAdapter(),
    new AntigravityJobDispatchAdapter(),
  ].map((adapter) => enforceJobExecutionPolicy(adapter, context.executionPolicy));
}

export async function runBroker(
  socketPath = brokerSocketPath,
  stateDirectory = appStateDirectory,
): Promise<BrokerServer> {
  // Recovery writes to single-writer stores before the RPC socket begins listening.
  const unlock = await tryAcquireFileLock(resolve(stateDirectory, "broker.lock.sqlite"));
  if (!unlock) throw Object.assign(new Error("A Cyberdeck broker is already starting or running"), { code: "BROKER_ALREADY_RUNNING" });
  let held = true;
  const release = () => {
    if (held) unlock();
    held = false;
  };
  try {
    return await startBroker(socketPath, stateDirectory, release);
  } catch (error) {
    release();
    throw error;
  }
}

async function startBroker(socketPath: string, stateDirectory: string, release: () => void): Promise<BrokerServer> {
  const notificationInbox = new OrchestratorNotificationStore(stateDirectory);
  await notificationInbox.load();
  const evidence = composeStrigoiEvidence(stateDirectory);
  const { orchestratorStore, artifactStore, instructionStore, workflowStore } = evidence;
  const journal = new Journal(stateDirectory);
  const localActivity = await openActivityRecorder(resolve(stateDirectory, "activity"));
  const claudeConversations = new ClaudeConversationBindingStore(stateDirectory);
  const codexConversations = new CodexConversationBindingStore(stateDirectory);
  let registry: SessionRegistry;
  const containerNativeSource = new ContainerNativeSource(resolve(stateDirectory, "containers"), evidence.transcriptContinuity.native);
  const transcripts = new ExecutionTranscriptStore(stateDirectory, { claudeConversations, codexConversations, continuity: evidence.transcriptContinuity }, containerNativeSource, (id) => {
    try { return registry?.get(id); } catch { return undefined; }
  });
  await transcripts.init();
  const cliPath = resolve(dirname(fileURLToPath(import.meta.url)), "../cli.js");
  const mcp = { nodePath: process.execPath, cliPath };
  const config = loadBrokerRuntimeConfig(resolve(stateDirectory, "config.json"));
  let sentry: SentrySink | undefined;
  let telemetry: ActivitySinkPort | undefined;
  if (config.sentry?.enabled === true) {
    try {
      sentry = new SentrySink({ enabled: true, dsn: config.sentry.dsn!, dailyCap: config.sentry.dailyEnvelopeCap!,
        sampleRate: config.sentry.sampleRate, budgetStateFile: resolve(stateDirectory, "activity", "telemetry-budget.json") });
      telemetry = sentry;
    } catch {
      telemetry = { record: () => {}, health: () => ({ enabled: false, degraded: true, code: "TELEMETRY_INITIALIZATION_FAILED" }) };
    }
  }
  const activity = withActivitySink(localActivity, telemetry);
  const nativeCapture = new TurnNativeCapture(resolve(stateDirectory, "activity", "native-cursors"), activity, transcripts, instructionStore);
  transcripts.attachNativeCapture(nativeCapture);
  const sessionStore = new SessionStore(stateDirectory);
  const fleetDetaches = new FleetDetachStore(stateDirectory);
  const fleetPreferences = new FleetPreferenceStore(stateDirectory);
  const fleetProjects = new FleetProjectService({ store: fleetPreferences, gitIn: gitOutputIn });
  const workerPreferences = new WorkerPreferenceStore(stateDirectory);
  const providerPermissions = new ProviderPermissionPreferenceStore(stateDirectory);
  const scoutReports = new ScoutReportStore(stateDirectory);
  const scoutEgress = new ScoutEgressGrantStore(stateDirectory);
  const modalAnswerGrants = new ModalAnswerGrantStore(stateDirectory);
  const modalAnswerPolicy = new ModalAnswerPolicy({
    grants: modalAnswerGrants,
    probe: new GitWorkspaceProbe(),
    resolveSessionCwd: (id, cwd) => executionRuntime.modalCwd(id, cwd),
  });
  // Provision-time avoidance: a worker spawned into a granted repository (or one of its linked
  // worktrees) has its cwd written into the provider's own trust store before the process exists,
  // so the folder-trust dialog never appears. Ungranted repositories keep today's behavior.
  const claudeTrust = new ClaudeWorkspaceTrust();
  const codexOrchestratorHome = new CodexOrchestratorHome();
  const codexTrust = new CodexWorkspaceTrust({
    configPath: resolve(codexOrchestratorHome.sourceDirectory, "config.toml"),
  });
  const grantGatedTrust = (writer: { trust(cwd: string): Promise<string> }) =>
    async (cwd: string): Promise<void> => {
      if (await modalAnswerPolicy.allowsWorkspaceTrust(cwd)) await writer.trust(cwd);
    };
  const recoveredSessions = await retainStartupThreads(
    {
      ...await evidence.startup(transcripts, sessionStore),
      catalog: sessionStore,
      scoutReports,
      claudeBindings: transcripts,
    },
    config.threadRetention,
    Date.now(),
  );
  let workerEvents: WorkerEventChannel;
  const executionRuntime = await brokerExecutionRuntime({ stateDirectory, config, activity,
    allowsWorkspaceTrust: (source) => modalAnswerPolicy.allowsWorkspaceTrust(source),
    adapters: { codex: new CodexProviderAdapter({ mcp, codexConversations, workspaceTrust: grantGatedTrust(codexTrust),
      orchestratorHome: codexOrchestratorHome }),
      claude: new ClaudeProviderAdapter({ mcp, stateDirectory, workspaceTrust: grantGatedTrust(claudeTrust) }),
      cursor: new CursorProviderAdapter({ mcp, stateDirectory }), antigravity: new AntigravityProviderAdapter({ mcp, stateDirectory }) },
    lookupSession: (id) => { try { return registry?.get(id); } catch { return undefined; } },
    submitEvent: (input) => workerEvents.submit(input),
  });
  registry = new SessionRegistry({
    hostProcessGroupAbsent,
    adapters: executionRuntime.adapters,
    sessionRuntimeFactory: createSessionRuntime,
    executions: executionRuntime.executions,
    workerTurnObservation: new WorkerTurnObservationAdapter(),
    journal,
    transcripts,
    store: sessionStore,
    recoveredSessions,
    scoutReports,
    worktreeProvisioner: new GitWorktreeProvisioner(),
    scoutWorkspaceState: captureScoutWorkspaceStateHash,
    config,
  });
  await registry.ready();
  // One pass, on the first broker start that has this code: the directories threads already live
  // in are the only evidence of the operator's projects that predates the registry. It runs before
  // the socket is listening so the first Fleet render never sees a half-seeded list.
  await fleetProjects.seed(recoveredSessions.map((record) => record.cwd)).catch(() => {
    // A machine without git, or with none of these directories left on disk, starts empty. The
    // operator registers projects by hand from there; refusing to boot over it would be worse.
  });
  let observedCoordination!: ObservedWorkerCoordinationService;
  const workerCoordination = new WorkerCoordinationRuntime({
    stateDirectory,
    recoveredSessions,
    orchestrators: orchestratorStore,
    createService: (store) => (observedCoordination = new ObservedWorkerCoordinationService({ store: activityCoordinationStore(store, activity) })),
  });
  await workerCoordination.start();
  evidence.sources.attachRelevance(workerCoordination.service);
  const workerLeaseCredentials = new BrokerWorkerLeaseCredentialCustodian();
  const orchestratorLiveness = new OrchestratorSessionLiveness({
    directory: new OrchestratorControllerDirectory(orchestratorStore), withAuthority: (work) => orchestratorStore.withAuthority(work),
    registry,
    coordination: workerCoordination.service,
    onError: (error) => console.error("Orchestrator lease liveness observation failed", error),
    custody: { credentials: workerLeaseCredentials, subjects: workerCoordination.service },
  });
  await orchestratorLiveness.start();
  // Each launch context has its own cached catalog. Codex stays on the first-party probe;
  // Cursor asks `agent models` through the same parser, and the two listings do not share a cache.
  const workerCapabilities = new WorkerCapabilityCatalog();
  const orchestratorCapabilities = new WorkerCapabilityCatalog({
    probe: new OrchestratorModelProbe(new CodexOrchestratorModelProbe(undefined, codexOrchestratorHome)),
  });
  const strigoiAdmission = new StrigoiAdmission(orchestratorStore.strigoi, orchestratorStore, registry);
  const attention = await createOrchestratorAttention(stateDirectory, { registry, bindings: orchestratorStore, coordination: observedCoordination, transcripts, inbox: notificationInbox, strigoi: strigoiAdmission, resident: orchestratorStore.strigoi }, evidence.attentionStore);
  const orchestrators = new OrchestratorManager(
    registry,
    orchestratorStore,
    workerPreferences,
    providerPermissions,
    (provider) => orchestratorCapabilities.resolve(provider),
    (binding, session) => attention.bindingChanged(binding).then(() => orchestratorLiveness.bindingSession(binding, session)),
    (binding) => attention.bindingRemoved(binding).then(() => orchestratorLiveness.bindingRemoved(binding)),
  );
  const notificationFeed = composeOrchestratorNotificationFeed({
    strigoi: strigoiAdmission,
    attention,
    inbox: notificationInbox,
    noticeFiles: new OrchestratorNoticeFiles(stateDirectory),
    bindings: orchestratorStore,
    registry,
    coordination: observedCoordination,
    instructionRepository: instructionStore,
  });
  const instructions = new InstructionQueue(registry, orchestratorStore, observeInstructionRepository(activityInstructionStore(instructionStore, activity, (id) => {
    try { return registry.get(id); } catch { return undefined; }
  }, (record, worker) => nativeCapture.captureInstruction(record, worker)), (record) => notificationFeed.observeInstruction(record)),
  (record) => (apply) => attention.admitWake(record, apply), strigoiAdmission);
  const workerBudgets = new WorkerBudgetEnforcer({
    registry,
    coordination: workerCoordination.service,
    instructions,
    transcripts,
    credentials: workerLeaseCredentials,
  });
  registry.setWorkerBudgetGate(workerBudgets);
  const agentControl = new AgentControlService(
    registry,
    orchestratorStore,
    transcripts,
    workerPreferences,
    {
      strigoi: strigoiAdmission,
      audit: journal,
      notifications: notificationInbox,
      providerPermissions,
      workerCoordination: workerCoordination.service,
      scoutEgress,
      workspaceProbe: new GitWorkspaceProbe(),
      workerCapabilities,
      workerBudgets,
      modalPolicy: modalAnswerPolicy,
    },
  );
  const { orchestratorPeers, workerControl, workflows } = composeOrchestratorMutationServices({
    workflowStore, registry, orchestratorStore, orchestrators, instructions, journal,
    coordination: workerCoordination.service, workerLeaseCredentials, modalAnswerPolicy, strigoiAdmission, residentLiveness: orchestratorLiveness,
  });
  const strigoi = await composeProductionStrigoi({ evidence, registry, transcripts, manager: orchestrators,
    legacyRetirementProbe: record => probeLegacyCodexRetirement(record, codexOrchestratorHome.directory),
    admission: strigoiAdmission, instructions, workflows, workerControl, attention, coordination: workerCoordination.service,
    credentials: workerLeaseCredentials, activity, onError: error => console.error("Strigoi lifecycle held", error) });
  instructions.start();
  await instructions.recoverLaunchInstructions(async (id) => {
    const ledger = await transcripts.readCompletionLedger(id);
    return { canonicalTurns: ledger.canonicalTurns, cancelled: initialInstructionReceipt(ledger).cancelled,
      pending: registry.initialInstructionRecoveryFailure(id) };
  });
  await notificationFeed.start(instructions);
  await workerBudgets.start();
  await instructions.recoverPendingInstructions(id => transcripts.readCompletionLedger(id));
  // The same custodian the control service uses, so a handed-off lease is immediately usable by
  // the orchestrator that received it rather than reporting OWNERSHIP_LOST on its next call.
  const workerHandoff = new WorkerHandoffService({
    coordination: workerCoordination.service,
    credentials: workerLeaseCredentials,
    registry,
    orchestrators: orchestratorStore,
    instructions,
  });
  workerEvents = new WorkerEventChannel(
    workerCoordination.service, registry, orchestratorStore, instructions,
    undefined, workerLeaseCredentials,
  );
  // Nothing durable is composed here on purpose: an nvim address only means anything while the
  // nvim that owns the pane it was derived from is still running, which a restarted broker cannot
  // know. It subscribes to session updates so a worker going terminal is a push, not a poll.
  const nvimBindings = new NvimBindingService({
    sessions: registry,
    onSessionUpdate: (listener) => registry.onSessionUpdate(listener),
    changes: worktreeChanges,
    notify: callNvim,
  });
  nvimBindings.start();
  const localWorkerControl = new LocalWorkerControlService({
    registry,
    budgets: workerCoordination.service,
  });

  // The control plane owns durable job state, admission, budgets, leases, and reconciliation. Its
  // runtime enforces the ordering: persistence, then recovery, then reconciliation, and only then is
  // admission opened. The B-owned dispatch adapters are composed in without being modified.
  const runtime = new ControlPlaneRuntime({
    stateDirectory,
    config,
    journal,
    jobStore: new JobStore(stateDirectory),
    artifacts: artifactStore,
    leaseStore: new LeaseStore(stateDirectory),
    adapters: (context) =>
      composeJobDispatchAdapters({ leases: context.leases, artifacts: artifactStore, executionPolicy: config.workerExecution }),
  });
  await runtime.start();

  let shuttingDown = false;
  let server: BrokerServer;
  const shutdown = async (reason: string): Promise<void> => {
    if (shuttingDown) return;
    shuttingDown = true;
    strigoi.dispose();
    // Admission stops first, then in-flight jobs drain and persist, then live sessions stop.
    await runtime.shutdown(reason);
    localWorkerControl.close();
    workerBudgets.close();
    notificationFeed.stop();
    instructions.stop();
    nvimBindings.stop();
    await executionRuntime.closeAdmission();
    await registry.stopAll();
    await executionRuntime.close();
    await orchestratorLiveness.flush();
    orchestratorLiveness.dispose();
    await sentry?.close().catch(() => undefined);
    await journal.append(brokerEvent("broker.shutdown", { reason, pid: process.pid }));
    await server.close();
  };

  server = new BrokerServer({
    onClosed: release,
    activity, strigoi: strigoi.control, executionHealth: executionRuntime.health,
    renewExecutionAttempt: async (input) => {
      if (!workerCoordination.service.hasCurrentLease(input)) return "not-running";
      return executionRuntime.executions.renewAttempt(input.sessionId, input.leaseExpiresAt);
    },
    ...(telemetry === undefined ? {} : { telemetry }),
    socketPath,
    registry,
    transcripts,
    orchestrators,
    agentControl,
    notifications: notificationFeed.control,
    attention,
    orchestratorPeers,
    instructions,
    workflows,
    controlPlane: runtime.controlPlane,
    controlPlaneRuntime: runtime,
    fleetDetaches,
    fleetPreferences,
    fleetProjects,
    nativeAgents: new CodexNativeAgentSources({ orchestratorHome: codexOrchestratorHome.directory, workerHome: codexOrchestratorHome.sourceDirectory, bindings: codexConversations }),
    workerPreferences,
    workerCapabilities,
    scoutEgress,
    modalAnswerGrants,
    orchestratorBindings: orchestratorStore,
    workerCoordination: workerCoordination.service,
    workerControl,
    workerHandoff,
    workerEvents,
    nvimBindings,
    localWorkerControl,
    onClose: () => instructionStore.close(),
    onShutdown: () => { void shutdown("request"); },
  });
  await server.listen();
  try {
    await journal.append(brokerEvent("broker.started", { socketPath, pid: process.pid }));
    strigoi.start();
  } catch (error) {
    await server.close();
    throw error;
  }

  process.once("SIGINT", () => { void shutdown("SIGINT"); });
  process.once("SIGTERM", () => { void shutdown("SIGTERM"); });
  return server;
}

const invokedPath = process.argv[1] === undefined ? undefined : resolve(process.argv[1]);
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.title = "cyberdeck-broker";
  await runBroker().catch((error) => {
    process.stderr.write(`${error instanceof Error ? error.stack ?? error.message : String(error)}\n`, () => process.exit(1));
  });
}
