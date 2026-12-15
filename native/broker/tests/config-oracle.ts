// node --import tsx native/broker/tests/config-oracle.ts > native/broker/tests/fixtures/config-oracle.json
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { loadBrokerRuntimeConfig } from "../../../src/runtime-config.js";

const image = "sha256:" + "ab".repeat(32);
const endpoint = "unix:///tmp/synthetic.sock";
const container = (overrides: object) => ({ containerRuntime: { endpoint, image, ...overrides } });
const claude = { kind: "claude-subscription", tokenFile: "/token" };
const codex = { kind: "codex-subscription", authFile: "/auth" };
const api = { kind: "api-key", file: "/key" };
const dsn = "https://key@errors.invalid/1";
const inputs: unknown[] = [
  {}, null, [], "bad", false, 1, { extension: true },
  ...[null, 1, 3.5, 0, "5", false, -1, Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER + 1]
    .map(maxConcurrentWorkers => ({ maxConcurrentWorkers })),
  ...[1, 0, null, "1", 2].map(maxDelegationDepth => ({maxDelegationDepth})),
  ...[0, null, -1, 0.1, 5].flatMap(n => [{replayBytes: n}, {workerStallSeconds: n}]),
  ...[{}, null, { defaultExecutor: "orbstack-container", hostProfile: "", containerProfile: "X" },
    { defaultExecutor: "local" }, { hostProfile: 1 }, { containerProfile: null }, { extra: true }]
    .map(workerExecution => ({workerExecution})),
  { containerRuntime: null }, { containerRuntime: {} }, { containerRuntime: { image } },
  { containerRuntime: { endpoint } },
  ...[{}, { image: image.toUpperCase() }, { image: "sha256:abc" }, { endpoint: "unix://relative" },
    { cpus: 0 }, { cpus: 0.5 }, { memoryBytes: 0 }, { memoryBytes: 1.5 }, { extra: 1 },
    { slots: 0 }, { slots: 5 }, { slots: 1.5 }, { network: "host" }, { codexWorkspaceIsolation: "x" },
    { attemptTimeoutMinutes: 0 }, { attemptTimeoutMinutes: 1441 }, { slots: 1, attemptTimeoutMinutes: 1 },
    { slots: 4, network: "none", attemptTimeoutMinutes: 1440, codexWorkspaceIsolation: "container",
      memoryBytes: 32, credentialFiles: {other: "/tmp/example"}, authentication: {claude, codex, vendor: api} },
    { credentialFiles: { codex: "relative" } }, { credentialFiles: [] }, { authentication: null },
    { credentialFiles: { codex: "/auth" }, authentication: { codex } },
    ...[{codex: claude}, {claude: codex}, {codex: {kind: "other"}}, {codex: { ...codex, authFile: "x" }},
      {codex: {...codex, extra: true}}, {claude: {...claude, keychainService: "service"}},
      {claude: {kind: claude.kind}}, {claude: {kind: claude.kind, keychainService: ""}},
      {claude: {kind: claude.kind, keychainService: "service"}}, {claude: {...claude, tokenFile: "relative"}},
      {vendor: {...api, file: "x"}}, {vendor: {...api, extra: true}}, {constructor: api}]
      .map(authentication => ({authentication})),
  ].map(container),
  ...[{}, null, {enabled: true}, {enabled: true, dsn}, {enabled: true, dailyEnvelopeCap: 1},
    {enabled: true, dsn, dailyEnvelopeCap: 0, sampleRate: 1}, {dailyEnvelopeCap: 100000, sampleRate: 0},
    {dailyEnvelopeCap: -1}, {dailyEnvelopeCap: 100001}, {dailyEnvelopeCap: 1.5}, {sampleRate: 1.1},
    {sampleRate: -0.5}, {enabled: "true"}, {extra: 1},
    ...["bad", "", " https://errors.invalid/1 ", "http:example.com", "mailto:a", "https://", "file://",
      "https://bad host/", "https://h:65536", "https://[::1]:443/1", "https://[::x]/1",
      "https://xn--", "https://xn--a", "https://xn--hello", "https://xn--abc-", "https://xn--a-ecp",
      "https://xn--bcher-kva", "https://💬.test", "https://０９", "https://a\u200db", "https://\u0301a",
      "https://\u200b", "https://\u00ad", "https://a\u00a0b", "https://a\u200bb", "https://.test",
      "http://1.2.3.0x10000000000000000", "http://1.2.3.400", "http://0x7f.1", "http://%20/", "custom:", "custom://", "http://exa\nmple.org"]
      .map(dsn => ({dsn})),
  ].map(sentry => ({sentry})),
  ...[{}, null, {maxAgeDays: null, maxThreads: null, keepPinned: false}, {maxAgeDays: 0.25, extension: 1},
    {maxAgeDays: 0}, {maxThreads: 1.5}, {maxThreads: 0}, {keepPinned: null}]
    .map(threadRetention => ({threadRetention})),
  ...[{}, null, {schemaVersion: 2, maxConcurrentJobs: 1, maxConcurrentPerRepository: 2, extension: 1},
    {schemaVersion: 0}, {maxConcurrentJobs: 0}, {maxConcurrentPerRepository: null},
    ...[{}, [], {codex: 0}, {"-bad": 1}, {"1bad": 1}, {Upper: 1}, {"ok-1": 2}, {"": 4}]
      .map(maxConcurrentPerProvider => ({maxConcurrentPerProvider})),
  ].map(concurrency => ({concurrency})),
  ...[{}, null, {schemaVersion: 2, maxJobs: 1, maxTotalTokens: 2, maxArtifactBytes: 3, maxWallClockMs: 4, extension: 5},
    {schemaVersion: -1}, {maxJobs: 0}, {maxTotalTokens: "3"}, {maxArtifactBytes: 0.5}, {maxWallClockMs: null}]
    .map(budget => ({budget})),
];
const sources = [null, "{", ...inputs.map(input => JSON.stringify(input)), '{"maxConcurrentWorkers":3.0}',
  '{"replayBytes":0,"replayBytes":1}', '{"ignored":1e400}', '{"replayBytes":1e400}',
  '{"ignored":' + "[".repeat(200) + "0" + "]".repeat(200) + "}"];
const dir = mkdtempSync(join(tmpdir(), "cd-config-oracle-"));
try {
  const path = join(dir, "config.json");
  const rows = sources.map(source => {
    if (source !== null) writeFileSync(path, source);
    try {
      return { source, expected: loadBrokerRuntimeConfig(path) };
    } catch (error) {
      if (!(error instanceof Error) || error.message !== `Invalid Cyberdeck broker config at ${path}`) throw error;
      return { source, expected: null };
    }
  });
  process.stdout.write("[\n" + rows.map(row => "  " + JSON.stringify(row)).join(",\n") + "\n]\n");
} finally {
  rmSync(dir, {recursive: true, force: true});
}
