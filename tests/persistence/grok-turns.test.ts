import { randomUUID } from "node:crypto";
import { lstat, mkdir, mkdtemp, readFile, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { grokTurnWriter, observeGrokTurn } from "../../src/persistence/grok-turns.js";
import { publishBinding, type GrokConfig } from "../../src/providers/grok/binding.js";

const roots: string[] = [];
afterEach(async () => { for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true }); });
const empty = { nativeFallbackAllowed: false, turns: [] };
const answer = "ANSWER ⛵\n\n### Summary\n\n```text\nGrok> literal prompt text\n  indented code\n```\n\nFinish";

async function setup() {
  const root = await realpath(await mkdtemp(join(tmpdir(), "grok-answers-")));
  roots.push(root);
  const id = randomUUID();
  const native = "isolated-" + randomUUID();
  const binding = join(root, "grok", "bindings", id + ".json");
  await mkdir(dirname(binding), { recursive: true });
  const config: GrokConfig = { id, cwd: root, kind: "worker", binding, sandbox: "read-only", model: "fixture",
    instructions: "private context must not appear", mcp: null };
  await publishBinding(config, native);
  const input = { sessionId: id, turnNumber: 1, cwd: root, createdAt: "2020-01-01T00:00:00.000Z" };
  const read = (turnNumber = 1, completed = turnNumber - 1) =>
    observeGrokTurn(root, { ...input, turnNumber }, completed);
  const path = (turn: number) => join(binding + ".turns", turn + ".json");
  return { root, input, path, config, native, read };
}

describe("Grok Build completed worker turns", () => {
  it("preserves code and whitespace exactly across a host reconnect", async () => {
    const f = await setup();
    expect(await f.read()).toBeUndefined();
    const publish = await grokTurnWriter(f.config, f.native, false);
    expect(await f.read()).toMatchObject(empty);
    await publish!(answer);
    expect((await lstat(f.path(1))).mode & 0o777).toBe(0o600);
    const bytes = await readFile(f.path(1), "utf8");
    expect(bytes).not.toContain("private context");
    const result = await f.read();
    expect(result).toMatchObject({ nativeSessionId: f.native, nativeActivity: "idle", nativeFallbackAllowed: false,
      turns: [{ providerTurnId: f.native + ":1", text: answer, transport: "provider-native" }] });
    expect(await f.read(1, 1)).toMatchObject(empty);
    expect(await f.read(2)).toMatchObject(empty);
    const continueSession = await grokTurnWriter(f.config, f.native, true);
    await continueSession!("second");
    expect(await f.read(2, 0)).toMatchObject(empty);
    expect((await f.read(2))?.turns[0]?.text).toBe("second");
    expect(await readFile(f.path(1), "utf8")).toEqual(bytes);
    await expect(publish!("collision")).rejects.toMatchObject({ code: "EEXIST" });
    expect((await f.read(2))?.turns[0]?.text).toBe("second");
    await rename(f.path(1), f.path(3));
    await expect(grokTurnWriter(f.config, f.native, true)).rejects.toThrow("incomplete");
  });

  it("rejects foreign, altered, truncated and indirect results without using the display", async () => {
    const f = await setup();
    const publish = await grokTurnWriter(f.config, f.native, false);
    await publish!(answer);
    expect(await observeGrokTurn(f.root, { ...f.input, cwd: "/" }, 0)).toMatchObject(empty);
    const contents = await readFile(f.path(1), "utf8");
    const p = JSON.parse(contents);
    for (const bad of [{ stopReason: "cancelled" }, { sessionId: randomUUID() }, { nativeSessionId: "other" },
      { turn: 2 }, { bindingHash: "bad" }, { text: answer.replace("ANSWER", "ANsWER") },
      { completedAt: "2019-01-01T00:00:00Z" }]) {
      await writeFile(f.path(1), JSON.stringify({ ...p, ...bad }));
      expect(await f.read()).toMatchObject(empty);
    }
    await writeFile(f.path(1), contents.slice(0, -3));
    expect(await f.read()).toMatchObject(empty);
    await rename(f.path(1), f.path(3));
    await writeFile(f.path(3), contents);
    await symlink(f.path(3), f.path(1));
    expect(await f.read()).toMatchObject(empty);
  });

  it("fails closed on changed bindings and requires an explicit orchestrator generation", async () => {
    const f = await setup();
    expect(await grokTurnWriter({ ...f.config, kind: "orchestrator" }, f.native, false)).toBeUndefined();
    await expect(grokTurnWriter({ ...f.config, kind: "orchestrator", generation: 1 }, f.native, false)).rejects.toThrow("binding mismatch");
    await expect(grokTurnWriter(f.config, "other", false)).rejects.toThrow("binding mismatch");
    const publish = await grokTurnWriter(f.config, f.native, false);
    await publish!(answer);
    await writeFile(f.config.binding, JSON.stringify({ id: f.config.id, nativeSessionId: f.native,
      cwd: f.root, kind: "worker", model: "changed" }));
    expect(await f.read()).toMatchObject(empty);
    await expect(publish!("late")).rejects.toThrow("binding changed");
  });
});
