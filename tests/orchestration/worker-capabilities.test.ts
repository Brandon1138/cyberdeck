import { describe, expect, it } from "vitest";
import {
  WORKER_PROVIDER_CAPABILITIES,
  capabilityModelEfforts,
  fallbackWorkerCapabilities,
  readWorkerCapabilities,
  validateWorkerSelection,
  workerProviderCapability,
} from "../../src/orchestration/worker-capabilities.js";

describe("worker provider capabilities", () => {
  it("exposes exact provider-native IDs and provider-specific effort ranges", () => {
    expect(WORKER_PROVIDER_CAPABILITIES).toEqual([
      expect.objectContaining({
        provider: "codex",
        models: ["gpt-5.6-luna", "gpt-5.6-terra", "gpt-5.6-sol", "gpt-5.3-codex-spark"],
        efforts: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
        approvalModes: ["prompt", "auto"],
      }),
      expect.objectContaining({
        provider: "claude",
        models: ["haiku", "sonnet", "opus", "fable"],
        // Legacy requests can normalize to Auto. New launches advertise only Auto.
        approvalModes: ["auto"],
      }),
      expect.objectContaining({
        provider: "cursor",
        // Effort is part of the slug, so the model list is the effort list; `efforts` stays empty and
        // an explicit effort is refused rather than folded into the slug.
        models: expect.arrayContaining([
          "composer-2.5",
          "gpt-5.6-sol-high",
          "claude-fable-5-high",
          "claude-opus-5-thinking-xhigh",
          "kimi-k3-max",
          "glm-5.2-high",
          "cursor-grok-4.5-high",
        ]),
        efforts: [],
        approvalModes: ["auto"],
      }),
      expect.objectContaining({
        provider: "antigravity",
        models: ["gemini-3.6-flash-low", "gemini-3.6-flash-medium", "gemini-3.6-flash-high",
          "gemini-4-neon-high", "claude-opus-5-5-high"],
        efforts: ["low", "medium", "high", "xhigh", "max"],
        approvalModes: ["prompt"],
      }),
      expect.objectContaining({
        provider: "grok",
        models: [],
        efforts: [],
        approvalModes: ["prompt"],
      }),
    ]);
  });

  it("accepts auto only for providers with a native mapped mode", () => {
    expect(validateWorkerSelection({
      provider: "claude",
      model: "opus",
      approvalMode: "auto",
    })).toEqual({ ok: true });
    expect(validateWorkerSelection({
      provider: "codex",
      model: "gpt-5.6-sol",
      approvalMode: "auto",
    })).toEqual({ ok: true });
    expect(validateWorkerSelection({
      provider: "cursor",
      model: "composer-2.5",
      approvalMode: "auto",
    })).toEqual({ ok: true });
  });

  it("refuses a Cursor effort value and the retired bare composer slug", () => {
    expect(validateWorkerSelection({
      provider: "cursor",
      model: "claude-fable-5-high",
      effort: "high",
    })).toEqual(expect.objectContaining({
      ok: false,
      code: "EFFORT_NOT_SUPPORTED",
      message: expect.stringContaining("no separate effort values"),
    }));
    expect(validateWorkerSelection({ provider: "cursor", model: "composer" }))
      .toEqual(expect.objectContaining({
        ok: false,
        code: "MODEL_NOT_ADVERTISED",
        message: expect.stringContaining("composer-2.5"),
      }));
  });

  it("rejects shorthand rather than translating it at launch", () => {
    expect(validateWorkerSelection({ provider: "codex", model: "luna", effort: "low" }))
      .toEqual(expect.objectContaining({
        ok: false,
        code: "MODEL_ID_NOT_CANONICAL",
        message: expect.stringContaining("gpt-5.6-luna"),
      }));
  });

  it("accepts native Claude aliases and exact Codex IDs", () => {
    expect(validateWorkerSelection({ provider: "claude", model: "haiku", effort: "low" }))
      .toEqual({ ok: true });
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-5.6-sol", effort: "ultra" }))
      .toEqual({ ok: true });
    expect(validateWorkerSelection({ provider: "claude", model: "fable", effort: "high" }))
      .toEqual({ ok: true });
  });

  it("requires Antigravity's installed effort-suffixed ID to match effort", () => {
    expect(validateWorkerSelection({ provider: "antigravity", model: "gemini-3.6-flash", effort: "low" }))
      .toEqual(expect.objectContaining({ ok: false, code: "MODEL_ID_NOT_CANONICAL" }));
    expect(validateWorkerSelection({
      provider: "antigravity",
      model: "gemini-3.6-flash-high",
      effort: "low",
    })).toEqual(expect.objectContaining({ ok: false, code: "MODEL_EFFORT_MISMATCH" }));
    expect(validateWorkerSelection({
      provider: "antigravity",
      model: "gemini-3.6-flash-low",
      effort: "low",
    })).toEqual({ ok: true });
  });

  it("holds a model to its own effort range, not the provider's whole line-up", () => {
    // codex reaches ultra; gpt-5.3-codex-spark does not, so the pairing is refused here rather
    // than at the CLI, and the refusal names what Spark itself accepts.
    const refused = validateWorkerSelection({
      provider: "codex",
      model: "gpt-5.3-codex-spark",
      effort: "ultra",
    });
    expect(refused).toEqual(expect.objectContaining({ ok: false, code: "MODEL_EFFORT_MISMATCH" }));
    expect(refused.ok === false && refused.message).toContain("low, medium, high, xhigh");

    expect(validateWorkerSelection({
      provider: "codex",
      model: "gpt-5.3-codex-spark",
      effort: "xhigh",
    })).toEqual({ ok: true });
    // Spark launches with no effort at all, and with the provider default.
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-5.3-codex-spark" }))
      .toEqual({ ok: true });
    // A model the catalog left unpinned still gets the provider's full range.
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-5.6-sol", effort: "ultra" }))
      .toEqual({ ok: true });
    // And an effort the provider does not have at all is still the provider-wide refusal.
    expect(validateWorkerSelection({ provider: "antigravity", model: "gemini-3.6-flash-low", effort: "ultra" }))
      .toEqual(expect.objectContaining({ ok: false, code: "EFFORT_NOT_SUPPORTED" }));
  });

  it("refuses the Spark label as a launch ID rather than translating it", () => {
    expect(validateWorkerSelection({ provider: "codex", model: "spark" }))
      .toEqual(expect.objectContaining({
        ok: false,
        code: "MODEL_ID_NOT_CANONICAL",
        message: expect.stringContaining("gpt-5.3-codex-spark"),
      }));
  });

  it("judges a selection against what the providers advertise now, not the stored catalog", () => {
    const listed = [{
      provider: "cursor" as const,
      // The slug MIK-81 reported unreachable: Cursor ships it, the stored catalog predates it.
      models: ["cursor-grok-4.6-high"],
      efforts: [],
      approvalModes: ["prompt" as const, "auto" as const],
      modelIdRule: "",
      notes: [],
    }];

    expect(validateWorkerSelection({ provider: "cursor", model: "cursor-grok-4.6-high" }))
      .toEqual(expect.objectContaining({ ok: false, code: "MODEL_NOT_ADVERTISED" }));
    expect(validateWorkerSelection({ provider: "cursor", model: "cursor-grok-4.6-high" }, listed))
      .toEqual({ ok: true });
    // And what the provider dropped stops being launchable, without a code change either.
    expect(validateWorkerSelection({ provider: "cursor", model: "cursor-grok-4.5-high" }, listed))
      .toEqual(expect.objectContaining({ ok: false, code: "MODEL_NOT_ADVERTISED" }));
  });

  it("bounds a refusal that would otherwise paste a provider's entire listing", () => {
    const many = Array.from({ length: 40 }, (unused, index) => `model-${index}`);
    const refusal = validateWorkerSelection({ provider: "codex", model: "absent" }, [{
      provider: "codex",
      models: many,
      efforts: [],
      approvalModes: [],
      modelIdRule: "",
      notes: [],
    }]);

    expect(refusal).toEqual(expect.objectContaining({ ok: false, code: "MODEL_NOT_ADVERTISED" }));
    expect(refusal.ok === false && refusal.message).toContain("and 28 more");
    expect(refusal.ok === false && refusal.message).not.toContain("model-39");
  });

  it("offers a slug only the effort it already names", () => {
    const codex = workerProviderCapability("codex")!;
    const antigravity = workerProviderCapability("antigravity")!;
    const cursor = workerProviderCapability("cursor")!;

    // The stored snapshot pins sol below the provider-wide range: it never listed `persistent`.
    expect(capabilityModelEfforts(codex, "gpt-5.6-sol")).toEqual(["low", "medium", "high", "xhigh", "max", "ultra"]);
    // Spark's slug names no effort; the catalog's own range for it answers instead.
    expect(capabilityModelEfforts(codex, "gpt-5.3-codex-spark"))
      .toEqual(["low", "medium", "high", "xhigh"]);
    expect(capabilityModelEfforts(antigravity, "gemini-3.6-flash-high")).toEqual(["high"]);
    expect(capabilityModelEfforts(cursor, "claude-opus-5-high")).toEqual([]);
  });

  it("launches persistent only on a model whose live listing names it", () => {
    const { modelEfforts: _snapshot, ...contract } = workerProviderCapability("codex")!;
    void _snapshot;
    const live = [{ ...contract, models: ["gpt-6.3-astra", "gpt-6-astra"],
      modelEfforts: { "gpt-6.3-astra": ["high", "ultra", "persistent"], "gpt-6-astra": ["high", "ultra"] } }] as const;
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-6.3-astra", effort: "persistent" }, live)).toEqual({ ok: true });
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-6-astra", effort: "persistent" }, live))
      .toMatchObject({ ok: false, code: "MODEL_EFFORT_MISMATCH" });
    expect(validateWorkerSelection({ provider: "codex", model: "gpt-5.6-sol", effort: "persistent" }))
      .toMatchObject({ ok: false, code: "MODEL_EFFORT_MISMATCH" });
  });

  it("serves the stored catalog as a stand-in that says why it is one", () => {
    expect(fallbackWorkerCapabilities("the broker is unreachable", "claude")).toEqual([
      expect.objectContaining({
        provider: "claude",
        source: "fallback-catalog",
        fallbackReason: "the broker is unreachable",
      }),
    ]);
  });

  it("falls back with the broker failure when live capability read fails", async () => {
    await expect(readWorkerCapabilities({
      provider: "codex",
      requestCapabilities: async () => {
        throw new Error("connection closed");
      },
    })).resolves.toEqual([
      expect.objectContaining({
        provider: "codex",
        source: "fallback-catalog",
        fallbackReason: "the broker could not serve provider capabilities: connection closed",
      }),
    ]);
  });

  it("carries the execution support matrix on every provider and refuses fallback to another executor", () => {
    for (const entry of WORKER_PROVIDER_CAPABILITIES) {
      expect(entry.execution, entry.provider).toBeDefined();
      expect(entry.execution!.host.status).toBe("supported");
      const container = entry.execution!.container;
      if (container.status === "unproved") { expect(container.gate).toContain("canary"); expect(container.transports.length).toBeGreaterThan(0); }
      if (container.status === "unsupported") { expect(container.reason).toContain("CONTAINER_PROVIDER_UNSUPPORTED"); expect(container.transports).toEqual([]); }
      expect(container.status).not.toBe("supported");
      expect(container.refused).toContain("job dispatch");
    }
    expect(fallbackWorkerCapabilities("offline", "codex")[0]?.execution?.container.status).toBe("unproved");
  });
});
