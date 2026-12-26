// From repo root, node --import tsx native/broker/tests/oracles/rt-prov-a/generate.ts
// Only synthetic input. No providers, sockets, ambient settings or real state.
import { mkdtemp, mkdir, writeFile, readFile, readdir, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { ClaudeProviderAdapter } from "../../../../../src/providers/claude.js";
import { ClaudeWorkspaceTrust } from "../../../../../src/providers/claude/workspace-trust.js";
import { runClaudeTranscriptRebind } from "../../../../../src/providers/claude/transcript-hook.js";
import { ClaudeConversationBindingStore } from "../../../../../src/persistence/claude-conversation-bindings.js";
import { buildClaudeHeadlessCommand } from "../../../../../src/providers/claude/headless-command.js";
import { ClaudeStreamDecoder } from "../../../../../src/providers/claude/stream-codec.js";
import { ClaudeJobDispatchAdapter, type ClaudeProcessHandle } from "../../../../../src/providers/claude/dispatch-adapter.js";
import { CodexProviderAdapter } from "../../../../../src/providers/codex.js";
import { CodexOrchestratorModelProbe } from "../../../../../src/providers/codex-orchestrator-model-probe.js";
import { parseModelListing } from "../../../../../src/orchestration/worker-capability-catalog.js";
import { buildProviderChildEnvironment } from "../../../../../src/providers/launch-environment.js";
import { resolvedLaunchRecord } from "../../../../../src/providers/launch-record.js";
import { applyWorkerMode } from "../../../../../src/providers/worker-mode.js";
import { addWorkerReportingGuidance } from "../../../../../src/providers/worker-reporting.js";
import { providerImageInput, imageInputRefusal } from "../../../../../src/providers/image-input.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import type { JobRequest } from "../../../../../src/domain/job.js";
import type { DispatchRequest } from "../../../../../src/domain/dispatch.js";

const root = await mkdtemp(join(tmpdir(), "rt-prov-a-"));
const now = () => "2026-12-16T00:01:02.345Z";
const id = "11111111-1111-4111-8111-111111111111";
const cwd = "/fixture/O'Brien home";
const nativeSessionId = "native-123";
const mcp = { nodePath: "/node bin/node", cliPath: "/O'Brien/dist/src/cli.js" };
const stateDirectory = "/fixture/state $dir";
const source = {
  USER: "fake", PATH: "/fixture/bin", HOME: cwd, TERM: "vt100", LC_MESSAGES: "C",
  CLAUDE_CONFIG_DIR: "/fixture/config", ANTHROPIC_BASE_URL: "http://proxy/claude",
  CODEX_HOME: "/fixture/codex", OPENAI_BASE_URL: "http://proxy/openai", SECURITYSESSIONID: "123",
  HTTPS_PROXY: "http://proxy", no_proxy: "localhost", NODE_EXTRA_CA_CERTS: "/tls",
  SSH_AUTH_SOCK: "/forbidden", CYBERDECK_PROCESS_ROLE: "spoof", CYBERDECK_WORKER_MODE: "spoof",
  ENABLE_TOOL_SEARCH: "false", DISABLE_UPDATES: "0", SECRET: "drop", PWD: "/wrong",
};
const operator = JSON.stringify({ mcpServers: {
  docs: { type: "stdio", command: "docs", args: ["--name", "a'b"], options: { "11": true, "3": "a", small: 1e-7 } },
  search: { type: "http", url: "https://example.invalid" },
  cyberdeck: { command: "wrong" }, unused: { command: "other" },
} });
const voice = JSON.stringify({ voice: { mode: "hold", autoSubmit: false, extra: ["🎤", "\ud800"] },
  other: 12, voiceEnabled: true, env: { ANTHROPIC_BASE_URL: "http://proxy" } });
const workerList = JSON.stringify({ servers: [" docs ", "cyberdeck", "missing", "docs"] });
const orcList = JSON.stringify({ servers: ["search", "docs", "cyberdeck"] });
const inputs = { id, cwd, nativeSessionId, mcp, stateDirectory, source, operator, voice, workerList, orcList, now: now() };
const base = { id, cwd, provider: "claude", sandbox: "workspace-write", model: "opus", createdAt: now() };
const workspace = { provisioning: "existing", worktreePath: "/work",
  writableRoots: ["/z/../z", "/work/", "/a", "/z"] };
const worker = { ...base, kind: "worker", approvalMode: "auto", effort: "high",
  providerInstructions: "do this\nexactly 🎸\n", name: "test worker", workerMode: "caveman" };
const orc = { ...worker, kind: "orchestrator", sandbox: "workspace-write", workspace, workerMode: "normal" };
const codex = { ...orc, provider: "codex", model: "gpt-one", imageAttachments: ["/a one.png", "/b.png"] };
const prompt = "--task\n'quoted' 🧭";

async function tree(dir: string) {
  const out = [];
  for (const path of (await readdir(dir, { recursive: true })).sort()) {
    const info = await stat(join(dir, path));
    out.push({ path, mode: info.mode & 0o777, ...(info.isFile() ? { body: await readFile(join(dir, path), "utf8") } : {}) });
  }
  return out;
}

type PlanCase = { session: unknown, resume?: boolean, bare?: boolean, noHooks?: boolean, malformed?: boolean };
async function launch(input: PlanCase) {
  const directory = join(root, "launch");
  await mkdir(directory, { recursive: true });
  const session = structuredClone(input.session) as SessionRecord;
  const operatorSettingsPath = join(root, "settings.json");
  const allowlistPath = join(root, session.kind + "-mcp.json");
  const operatorConfigPath = join(root, ".claude.json");
  await writeFile(operatorConfigPath, operator);
  await writeFile(operatorSettingsPath, input.malformed ? '{"voice":false,"voiceEnabled":true}' : voice);
  await writeFile(allowlistPath, input.malformed ? '{"servers":["search",""]}' : session.kind === "worker" ? workerList : orcList);
  const calls: unknown[] = [];
  const common = { directory, nativeSessionId, sourceEnvironment: source, ...(input.bare ? {} : { mcp }),
    workspaceTrust: async (path: string) => { calls.push(["trust", path]); } };
  const adapter = session.provider === "claude" ? new ClaudeProviderAdapter({
    ...common, ...(!input.noHooks ? { stateDirectory } : {}), operatorSettingsPath,
    mcpAllowlist: { allowlistPath, operatorConfigPath },
  }) : new CodexProviderAdapter({
    ...common,
    orchestratorHome: { directory: "/fixture/rc", prepare: async () => { calls.push(["home"]); } },
    runCommand: async (executable, args, options) => {
      calls.push(["command", executable, args, options]);
      return '{"status":"connected"}';
    },
    resolveDeveloperInstructions: async options => { calls.push(["read", options]); return "inherited"; },
  });
  const spec = input.resume ? adapter.buildResumeSpec(session) : adapter.buildLaunchSpec(session, prompt);
  await adapter.prepareLaunch(session, spec);
  const files = await tree(directory);
  if (adapter instanceof ClaudeProviderAdapter) await adapter.cleanupLaunch(session);
  const record = resolvedLaunchRecord(spec, input.resume ? "resume" : "launch", now());
  return { input, spec, record, files, calls, marker: session.codexActorMarker ?? false,
    submit: adapter.submitInput(prompt).toString(), key: adapter.submitKey().toString() };
}

async function trust(before?: string) {
  const dir = await mkdtemp(join(root, "trust-"));
  const settingsPath = join(dir, ".claude.json");
  if (before !== undefined) await writeFile(settingsPath, before, { mode: 0o600 });
  const writer = new ClaudeWorkspaceTrust({ settingsPath, canonicalize: async () => cwd });
  await writer.trust("/link");
  await writer.trust("/link");
  return { before, files: await tree(dir) };
}
async function rebind() {
  const dir = await mkdtemp(join(root, "bind-"));
  const store = new ClaudeConversationBindingStore(dir, { now });
  const payload = JSON.stringify({ session_id: nativeSessionId, transcript_path: "/fixture/native.jsonl", cwd,
    source: "clear", ignored: true });
  const result = await runClaudeTranscriptRebind({ sessionId: id, store, payload });
  return { payload, result, files: await tree(dir) };
}

async function dispatch(request: JobRequest, cancel: boolean) {
  let exit: Parameters<ClaudeProcessHandle["onExit"]>[0] = () => { throw Error("missing exit callback"); };
  const adapter = new ClaudeJobDispatchAdapter({ now, headless: { sourceEnvironment: source },
    spawn: () => ({ onExit: cb => { exit = cb; }, onStdout() {}, onStderr() {}, kill() {}, writeStdin() {}, endStdin() {} }) });
  const envelope = { schemaVersion: 1, jobId: id, correlationId: "22222222-2222-4222-8222-222222222222", request } as DispatchRequest;
  const reports: unknown[] = [];
  adapter.onReport(report => reports.push(report));
  const unknown = await adapter.cancel(envelope);
  const accepted = await adapter.dispatch(envelope);
  const cancellation = cancel ? await adapter.cancel({ ...envelope, reason: "stop" }) : undefined;
  exit(0, null);
  const terminal = await adapter.cancel(envelope);
  return { envelope, unknown, accepted, cancellation, terminal, reports };
}

async function generate() {
  const launches = [];
  for (const item of [
    { session: base, bare: true }, { session: base }, { session: worker }, { session: worker, resume: true },
    { session: orc }, { session: orc, resume: true }, { session: orc, noHooks: true, malformed: true },
    { session: orc, bare: true }, { session: { ...worker, sandbox: "workspace-write", approvalMode: "prompt" }, malformed: true },
    { session: codex }, { session: { ...codex, providerInstructions: undefined }, resume: true },
    { session: { ...codex, kind: "worker", providerInstructions: undefined } },
    { session: { ...codex, kind: "worker", executor: "orbstack-container", providerInstructions: undefined }, bare: true },
  ]) launches.push(await launch(item));
  const errors = [ { ...base, model: undefined }, { ...base, effort: "ultra" }, { ...base, sandbox: "read-only", workspace },
    { ...base, sandbox: "read-only" } ].map(session => {
    try { new ClaudeProviderAdapter().buildResumeSpec(session as unknown as SessionRecord); }
    catch (e) { const error = e as Error & { code: string }; return { session, code: error.code, message: error.message }; }
    throw Error("expected refusal");
  });
  const trustFiles = [
    await trust(),
    await trust('{"version":1.0,"projects":{"/other":{"hasTrustDialogAccepted":true},"/fixture/O\'Brien home":{"note":"a \\"b\\": {},[]","hasTrustDialogAccepted":false,"x":1e-7}},"nested":[[],{},true,null,"\\ud800"]}'),
  ];
  const env = { ...source, DISPLAY: ":0", XDG_RUNTIME_DIR: "/session", WSL_DISTRO_NAME: "demo", XDG_DATA_HOME: "/data" };
  const environments = (["linux", "darwin"] as const).flatMap(platform =>
    (["claude", "codex", "other"] as const).map(provider => ({ platform, provider, env: buildProviderChildEnvironment({
      source: env, cwd, provider, platform, terminal: "pipe", identity: { role: "worker" },
      grant: { sshAuthSock: "/grant" }, disableUpdates: true,
    }) })));
  const request = { schemaVersion: 1, provider: "claude", cwd, sandbox: "workspace-write",
    instruction: prompt, model: "opus" } as JobRequest;
  process.env.CYBERDECK_CAVEMAN_SKILL = join(root, "missing");
  const headless = [request, { ...request, workerMode: "caveman" } as JobRequest]
    .map((job, i) => ({ job, command: buildClaudeHeadlessCommand(job, { sourceEnvironment: source, includePartialMessages: i === 1 }) }));
  const stream = ' \r\n{"emoji":"🧭","n":1.0}\r\nfalse\nnot-json\n{"partial":';
  const decoder = new ClaudeStreamDecoder();
  const frames = [...decoder.push(Buffer.from(stream)), ...decoder.flush()];
  const probeOutput = JSON.stringify({ models: [
    { slug: "hidden", visibility: "hide" }, { slug: " gpt-x ", display_name: " Test ", visibility: "list",
      supported_reasoning_levels: [{ effort: "max" }, { effort: "max" }, { effort: "wrong" }] },
    { slug: "gpt-x", visibility: "list" }, { slug: "bad id", visibility: "list" }, { slug: "abc", visibility: "list" },
  ] });
  const probeCalls: unknown[] = [];
  const saved = process.env;
  process.env = { ...source };
  const probe = new CodexOrchestratorModelProbe(async (exe, args, options) => {
    probeCalls.push([exe, args, options]);
    return { stdout: probeOutput };
  }, { directory: "/fixture/rc", prepare: async () => { probeCalls.push("home"); } });
  const listing = await probe.list("codex");
  process.env = saved;
  const labels = "Available models\n -flag\nfoo - Foo\nbar\t XYZ \nfoo\nother";
  const skill = "---\nname: terse\n---\n\nBe terse.\n";
  const path = join(root, "skill.md");
  await writeFile(path, skill);
  const images = ["codex", "claude", "cursor", "antigravity", "future"].map(provider => ({
    provider, input: providerImageInput(provider), refusal: imageInputRefusal(provider, 2),
  }));
  return { inputs, prompt, launches, errors, trustFiles, rebind: await rebind(), env, environments, headless,
    dispatch: [await dispatch(request, false), await dispatch(request, true)], stream, frames,
    probeOutput, probeCalls, listing, labels, models: parseModelListing(labels), skill,
    policy: applyWorkerMode(prompt, "caveman", { CYBERDECK_CAVEMAN_SKILL: path }),
    guidance: [false, true].map(container => addWorkerReportingGuidance(prompt, id, container)), images };
}

try {
  const launcher = fileURLToPath(new URL("../../../../../src/providers/codex/remote-mcp-launch.ts", import.meta.url));
  const loader = createRequire(import.meta.url).resolve("tsx");
  const data = await generate();
  const normalized = JSON.stringify(data).replaceAll(root, "/fixture/root")
    .replaceAll(launcher, "/fixture/remote-mcp-launch.ts").replaceAll(loader, "/fixture/tsx.js");
  await writeFile(new URL("expected.json", import.meta.url), normalized + "\n");
} finally {
  await rm(root, { recursive: true, force: true });
}
