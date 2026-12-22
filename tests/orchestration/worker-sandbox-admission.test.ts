import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import {
  fallbackWorkerCapabilities,
  readWorkerCapabilities,
  validateWorkerSelection,
  workerProviderCapability,
} from "../../src/orchestration/worker-capabilities.js";

describe("Antigravity worker sandbox discovery", () => {
  it("advertises the same interactive edit policy to the native broker and offline clients", () => {
    const snapshot = workerProviderCapability("antigravity")!;
    const [offline] = fallbackWorkerCapabilities("offline", "antigravity");
    const contracts = JSON.parse(readFileSync(new URL(
      "../../native/broker/src/methods/agents/contracts.json", import.meta.url,
    ), "utf8"));
    // Keep the generated broker contract in lockstep with the TypeScript catalog.
    const native = Object.values(contracts).filter(Array.isArray)
      .flat().find((entry) => entry?.provider === "antigravity");
    for (const entry of [snapshot, offline, native]) {
      expect(entry).toMatchObject({
        approvalModes: ["prompt"],
      });
      expect(entry.unsupportedSandboxes ?? []).not.toContain("workspace-write");
      expect(entry.notes.join(" ")).toContain("workspace-write");
    }
  });

  it("admits a newly listed model for prompted edits and rejects automatic approval", async () => {
    const base = workerProviderCapability("antigravity")!;
    const published = await readWorkerCapabilities({
      requestCapabilities: async () => [{
        ...base,
        models: ["example-model-high"],
        source: "provider-query",
        observedAt: "2026-01-01T00:00:00.000Z",
      }],
    });
    const picked = {
      provider: "antigravity", model: "example-model-high", effort: "high", approvalMode: "prompt",
    } as const;
    expect(validateWorkerSelection(picked, published)).toEqual({ ok: true });
    expect(validateWorkerSelection({ ...picked, sandbox: "workspace-write" }, published))
      .toEqual({ ok: true });
    expect(validateWorkerSelection({ ...picked, sandbox: "workspace-write", approvalMode: "auto" }, published))
      .toMatchObject({ ok: false, code: "APPROVAL_MODE_NOT_SUPPORTED" });
    expect(validateWorkerSelection({ ...picked, sandbox: "read-only" }, published))
      .toEqual({ ok: true });
    expect(validateWorkerSelection({ provider: "codex", sandbox: "workspace-write" }))
      .toEqual({ ok: true });
  });
});
