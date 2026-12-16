// From the repository root, run node --import tsx native/broker/tests/oracles/fix-providers/generate.ts
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { buildCursorHeadlessCommand } from "../../../../../src/providers/cursor/commands.js";
import { buildAntigravityHeadlessCommand } from "../../../../../src/providers/antigravity/commands.js";

const root = await mkdtemp(join(tmpdir(), "provider-oracle-"));
try {
  const projects = join(root, "projects");
  const sessions = join(root, "threads", "claude-conversations");
  const store = new ThreadTranscriptStore(root, { claudeProjectsDirectory: projects });
  const sessionId = "10000000-0000-4000-8000-000000000001";
  const createdAt = "2026-12-16T00:00:00.000Z";
  const input = { sessionId, provider: "claude", cwd: "/workspace", createdAt, turnNumber: 1, allowFallback: true } as const;
  const path = join(projects, "-workspace", sessionId + ".jsonl");
  const binding = (session: string, cwd: string) => writeFile(join(sessions, session + ".json"),
    JSON.stringify({sessionId: session, nativeSessionId: sessionId, transcriptPath: path, cwd, source:"startup", observedAt: createdAt}));
  const read = async () => {
    const row = await store.observeProviderTurns(input);
    return { status: row.nativeSourceStatus, reason: row.nativeSourceReason,
      allowed: row.nativeFallbackAllowed, data: row.turns.map(turn => turn.data) };
  };
  const missing = await read();
  await mkdir(join(projects, "-workspace"), {recursive:true});
  await writeFile(path, "{}\n");
  await read();
  await rm(path);
  const afterBound = await read();
  await mkdir(sessions, {recursive:true});
  await binding(sessionId, "/foreign");
  const foreign = await read();
  await binding(sessionId, input.cwd);
  await binding("20000000-0000-4000-8000-000000000002", input.cwd);
  const duplicate = await read();

  const policy = "---\nname: fixture\n---extra: value\n---\nRULE\n";
  process.env.CYBERDECK_CAVEMAN_SKILL = join(root, "policy.md");
  await writeFile(process.env.CYBERDECK_CAVEMAN_SKILL, policy);
  const request = {schemaVersion: 1, cwd:"/", sandbox:"read-only", instruction:"task", workerMode:"caveman"} as const;
  const cursor = buildCursorHeadlessCommand({...request, provider: "cursor"}, {sourceEnvironment: {}}).args.at(-1);
  const antigravity = buildAntigravityHeadlessCommand({...request, provider:"antigravity"}, {sourceEnvironment:{}}).args[1];
  if (!cursor || cursor !== antigravity) throw Error("Provider policy mismatch");
  const expected = {missing, afterBound, foreign, duplicate, policy, prompt:cursor};
  await writeFile(new URL("expected.json", import.meta.url), JSON.stringify(expected, null, 2)+"\n");
} finally {
  await rm(root,{recursive:true,force:true});
}
