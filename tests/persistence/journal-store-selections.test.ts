import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import type { InstructionRecord } from "../../src/domain/instruction.js";
import { FleetPreferenceStore } from "../../src/persistence/fleet-preference-store.js";
import { InstructionStore } from "../../src/persistence/instruction-store.js";
import { OrchestratorStore } from "../../src/persistence/orchestrator-store.js";
import { actor, at, fixture, successor, target } from "../orchestration/strigoi-admission-fixture.js";

const roots: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  await Promise.all(roots.splice(0).map(path => rm(path, { recursive: true, force: true })));
});

async function directory() {
  const root = await mkdtemp(join(tmpdir(), "journal-select-"));
  roots.push(root);
  return root;
}

it("keeps mailbox order and only the original and latest effective targets on continuation", async () => {
  const root = await directory();
  const store = new InstructionStore(root);
  const first: InstructionRecord = { ...fixture().record, logicalRecipient: { kind: "resident", key: "resident:strigoi" } };
  const second = { ...fixture().record, id: randomUUID(), targetSessionId: successor };
  await store.put(first);
  await store.put(second);
  const receipt = { instructionId: first.id, originalActorSessionId: actor, originalTargetSessionId: target,
    transitionId: "one", incarnation: 2, generation: 1, effectiveActorSessionId: actor, effectiveTargetSessionId: successor, at };
  const moved = { ...first, continuations: [receipt] };
  await store.put(moved);
  expect(await store.list(successor)).toEqual([moved, second]);
  const finalTarget = randomUUID();
  const movedAgain = { ...first, continuations: [receipt,
    { ...receipt, transitionId: "two", incarnation: 3, effectiveTargetSessionId: finalTarget }] };
  await store.put(movedAgain);
  await store.put({ ...second, status: "completed" });
  for (const reader of [store, new InstructionStore(root)]) {
    expect(await reader.list(target)).toEqual([movedAgain]);
    expect(await reader.list(finalTarget)).toEqual([movedAgain]);
    expect(await reader.list(successor)).toEqual([{ ...second, status: "completed" }]);
    expect(await reader.listUnsettled()).toEqual([movedAgain]);
  }
});

it("selects one binding, preserves first-key precedence across rebinds, and removes stale lookup entries", async () => {
  const root = await directory();
  const store = new OrchestratorStore(root);
  const scope = { kind: "fleet" as const };
  const binding = (key: string, sessionId: string) => ({
    key, sessionId, kind: "primary" as const, scope, provider: "codex" as const, sandbox: "read-only" as const, cwd: "/repo",
    grant: { subjectSessionId: sessionId, capabilities: ["thread.list" as const], scope }, createdAt: at, updatedAt: at,
  });
  await store.put(binding("first", actor));
  await store.put(binding("second", target));
  await store.put(binding("first", target));
  expect(await store.findBySessionId(actor)).toBeUndefined();
  expect(await store.findBySessionId(target)).toEqual(binding("first", target));
  await store.reset("first", at);
  const clone = vi.spyOn(globalThis, "structuredClone");
  const selected = await store.findBySessionId(target);
  expect(selected).toEqual(binding("second", target));
  selected!.grant.capabilities.length = 0;
  expect(await store.get("second")).toEqual(binding("second", target));
  expect(clone.mock.calls.some(([value]) => value instanceof Map)).toBe(false);
  await store.reset("second", at);
  expect(await store.findBySessionId(target)).toBeUndefined();
});

it("clones just a scalar for a preference flag while returning isolated project maps", async () => {
  const store = new FleetPreferenceStore(await directory());
  await store.setProject("/repo", true);
  (await store.projectDispositions()).clear();
  const clone = vi.spyOn(globalThis, "structuredClone");
  expect(await store.nvimLayoutEnabled()).toBe(true);
  expect(clone.mock.calls).toEqual([[true]]);
  expect(await store.listProjects()).toEqual(["/repo"]);
});
