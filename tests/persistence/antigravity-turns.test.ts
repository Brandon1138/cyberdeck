import { randomUUID } from "node:crypto";
import { appendFile, lstat, mkdir, mkdtemp, readFile, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { AntigravityConversationBindingStore } from "../../src/persistence/antigravity-conversation-bindings.js";
import { recordAntigravityTurn } from "../../src/cli/antigravity-turn-hook.js";
import { observeAntigravityTurn } from "../../src/persistence/antigravity-turns.js";
import { NativeTurnActivity } from "../../src/orchestration/session/worker-turn-native-state.js";

const roots: string[] = [];
afterEach(async () => { for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true }); });
const pair = (step: number, question: string, answer: string) => [
  { step_index: step, source: "USER_EXPLICIT", type: "USER_INPUT", status: "DONE", content: question },
  { step_index: step + 1, source: "MODEL", type: "PLANNER_RESPONSE", status: "DONE", content: answer },
].map(row => JSON.stringify(row) + "\n").join("");

async function fixture(file = "transcript.jsonl") {
  const root = await realpath(await mkdtemp(join(tmpdir(), "agy-results-")));
  roots.push(root);
  const sessionId = randomUUID(), conversationId = randomUUID();
  const cwd = join(root, "workspace");
  const transcriptPath = join(root, ".gemini", "antigravity-cli", "brain", conversationId,
    ".system_generated", "logs", file);
  const turnDir = join(root, "threads", "antigravity-results", sessionId);
  const base = { cwd, transcriptPath, conversationId };
  const bindings = new AntigravityConversationBindingStore(root);
  await bindings.record({ sessionId, payload: base });
  await mkdir(dirname(transcriptPath), { recursive: true });
  const a = pair(0, "q1", "JADE-一");
  await writeFile(transcriptPath, a);
  const hook = (event: string, overrides: Record<string, unknown> = {}, now = "2026-12-22T01:00:00.000Z") =>
    recordAntigravityTurn({ stateDirectory: root, sessionId, event, now: () => now,
      payload: JSON.stringify({ ...base, hookEventName: event, rootConversationId: conversationId,
        lastUserInput: "q1", fullyIdle: true, terminationReason: "NO_TOOL_CALL", ...overrides }) }, root);
  const input = { sessionId, turnNumber: 1, cwd, createdAt: "2026-12-22T00:00:00.000Z" };
  const read = (turnNumber = 1, completed = turnNumber - 1) =>
    observeAntigravityTurn(root, { ...input, turnNumber }, completed);
  return { root, turnDir, bindings, base, input, hook, read, transcriptPath, a };
}

const pending = { nativeFallbackAllowed: false, turns: [] };
describe("managed Antigravity worker evidence", () => {
  it("holds the receipt through a late Stop redraw and refreshes only an empty current composer", async () => {
    const f = await fixture();
    await f.hook("PreInvocation");
    await f.hook("Stop");
    const result = (await f.read())!;
    const activity = new NativeTurnActivity(f.input.createdAt);
    const idle = () => ({ inputReady: true, occupied: false, modalOpen: false });
    expect(activity.afterStop(result, 1, 1, true, "working", idle, 0)).toBeUndefined();
    expect(activity.afterStop(result, 2, 2, true, "working", idle, 2_500)).toBeUndefined();
    expect(activity.afterStop(result, 2, 3, true, "awaiting-input", idle, 3_000)).toBeUndefined();
    expect(activity.afterStop(result, 3, 3, true, "awaiting-input", idle, 3_100)).toEqual(result);
    for (const extra of [{ occupied: true }, { modalOpen: true }, { inputReady: false }]) {
      const field = () => ({ ...idle(), ...extra });
      expect(activity.afterStop(result, 4, 4, true, "awaiting-input", field, 5_000)).toBeUndefined();
      const quiet = activity.afterStop(result, 4, 4, true, "awaiting-input", field, 6_500);
      expect(quiet?.turns).toEqual(result.turns);
      expect(quiet?.nativeReadiness).toBeUndefined();
    }
    const blocked = activity.afterStop(result, 4, 4, true, "needs-input", idle, 10_000);
    expect(blocked?.turns).toEqual(result.turns);
    expect(blocked?.nativeReadiness).toBeUndefined();
    expect(activity.afterStop(result, 5, 5, true, "working", idle, 11_000)).toBeUndefined();
    const bounded = activity.afterStop(result, 6, 6, true, "working", idle, 41_000);
    expect(bounded?.turns).toEqual(result.turns);
    expect(bounded?.nativeReadiness).toBeUndefined();
    expect(activity.afterStop(result, 6, 6, false, "working", idle, 41_000)?.turns).toEqual(result.turns);
  });

  it("uses a bound Stop receipt once per ordinal and allows later appends", async () => {
    const f = await fixture();
    expect(await f.read()).toBeUndefined();
    await f.hook("PreInvocation");
    expect(await f.read()).toMatchObject(pending);
    await f.hook("Stop");
    const path = join(f.turnDir, "1.json");
    const proof = await readFile(path, "utf8");
    expect(proof).not.toContain("JADE");
    expect((await lstat(path)).mode & 0o777).toBe(0o600);
    await f.hook("Stop", {}, "2026-12-22T01:00:07.000Z");
    expect(await readFile(path, "utf8")).toEqual(proof);
    expect((await f.read(1))?.nativeReadiness?.nativeSessionId).toBe(f.base.conversationId);
    await appendFile(f.transcriptPath, pair(2, "q2", "JADE-二"));
    expect((await f.read(1))?.nativeReadiness).toBeUndefined();
    expect(await f.read(1)).toMatchObject({ nativeActivity: "idle", nativeFallbackAllowed: false,
      turns: [{ providerTurnId: f.base.conversationId + ":1", text: "JADE-一", transport: "provider-native" }] });
    expect(await f.read(1, 1)).toMatchObject(pending);
    expect(await f.read(2)).toMatchObject(pending);
    await f.hook("Stop", { lastUserInput: "q2" });
    expect(await f.read(2)).toMatchObject({ turns: [{ providerTurnId: f.base.conversationId + ":3", text: "JADE-二" }] });
    expect(await f.read(2, 0)).toMatchObject(pending);
  });

  it("ignores another conversation, cwd, continuation, subagent, cancellation or partial result", async () => {
    const f = await fixture();
    await f.hook("PreInvocation");
    for (const bad of [{ conversationId: randomUUID() }, { rootConversationId: randomUUID() },
      { transcriptPath: f.transcriptPath + ".tmp" }, { cwd: f.root }, { lastUserInput: "other" },
      { fullyIdle: false }, { continuationActive: true }, { terminationReason: "CANCELLED" }, { error: "err" },
      { hookEventName: "PreInvocation" }]) {
      await f.hook("Stop", bad);
      expect(await f.read()).toMatchObject(pending);
    }
    for (const bytes of [f.a.slice(0, -1), f.a.replace("MODEL", "TOOL"), f.a.replace("1,", "0,"),
      f.a.replace("JADE-一", ""), f.a.replace("DONE", "PENDING"), f.a + '{"step_index":2,"type":"TOOL_CALL"}\n']) {
      await writeFile(f.transcriptPath, bytes);
      await f.hook("Stop");
      expect(await f.read()).toMatchObject(pending);
    }
  });

  it("checks the entire wrapped request separately from provider metadata", async () => {
    const f = await fixture("transcript_full.jsonl");
    const wrapped = "<USER_REQUEST>\nq1\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nsettings\n</USER_SETTINGS_CHANGE>";
    await f.hook("PreInvocation");
    for (const bad of [wrapped.replace("q1", "prefix q1"), wrapped + "\n<USER_REQUEST>\nother\n</USER_REQUEST>",
      "noise" + wrapped, wrapped + "\nother"]) {
      await writeFile(f.transcriptPath, pair(0, bad, "wrong"));
      await f.hook("Stop");
      expect(await f.read()).toMatchObject(pending);
    }
    await writeFile(f.transcriptPath, pair(0, wrapped, "proof"));
    await f.hook("Stop");
    expect((await f.read())?.turns[0]?.text).toBe("proof");
  });

  it("requires the exact prefix, claimant, receipt and current session", async () => {
    const f = await fixture();
    await f.hook("Stop");
    expect((await f.read())?.turns.length).toBe(1);
    expect(await observeAntigravityTurn(f.root, { ...f.input, cwd: f.root }, 0)).toMatchObject(pending);
    expect(await observeAntigravityTurn(f.root, { ...f.input, createdAt: "2026-12-23T00:00:00Z" }, 0)).toMatchObject(pending);
    for (const bytes of [f.a.replace("JADE", "FAKE"), f.a.slice(0, -5)]) {
      await writeFile(f.transcriptPath, bytes);
      expect(await f.read()).toMatchObject(pending);
    }
    await writeFile(f.transcriptPath, f.a);
    const other = randomUUID();
    await f.bindings.record({ sessionId: other, payload: f.base });
    expect(await f.read()).toMatchObject(pending);
    await f.bindings.remove(other);
    const receipt = join(f.turnDir, "1.json");
    const proof = JSON.parse(await readFile(receipt, "utf8"));
    for (const changed of [{ sessionId: randomUUID() }, { turn: 3 }, { sha256: "" }, { length: 0 },
      { nativeSessionId: randomUUID() }, { offset: 1 }, { step: 0 }, { transcriptPath: f.root }]) {
      await writeFile(receipt, JSON.stringify({ ...proof, ...changed }));
      expect(await f.read()).toMatchObject(pending);
    }
    await writeFile(receipt, JSON.stringify(proof));
    expect((await f.read())?.turns[0]?.text).toBe("JADE-一");
    await rename(f.transcriptPath, f.transcriptPath + ".moved");
    await symlink(f.transcriptPath + ".moved", f.transcriptPath);
    expect(await f.read()).toMatchObject(pending);
  });
});
