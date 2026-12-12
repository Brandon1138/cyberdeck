import { expect, it, vi } from "vitest";
import { FleetRenderGate } from "../../src/client/fleet/render-gate.js";
import { renderTreeThread } from "../../src/client/fleet/render-tree.js";
import { renderCursorlessPickerFrame } from "../../src/client/fleet/picker-orchestrator.js";
import { normalizeState } from "../../src/client/fleet/normalize.js";
import { assistantPreview } from "../../src/client/fleet/visit-state.js";
import { createVisitPreferenceSaver } from "../../src/client/fleet/visit-preferences.js";
import { createFleetState } from "../../src/client/fleet/transport.js";
import type { FleetSnapshot, FleetThread } from "../../src/client/fleet/state.js";
import type { PullRequestSummary } from "../../src/client/pr-status.js";

function fixture() {
  const thread: FleetThread = { record: { id: "test", name: "Original", cwd: "/project", kind: "worker",
    executionState: "active", exitCode: null, pid: 7, provider: "codex", detached: true,
    attachmentState: "detached", sandbox: "read-only", childIds: [], createdAt: "2026-10-07T00:00:00Z",
    updatedAt: "2026-10-07T00:00:00Z", latestPreviewKind: "assistant", latestPreview: "A useful initial reply." } };
  const snapshot: FleetSnapshot = { currentLayout: "sessions", threads: [thread] };
  return { thread, snapshot, state: createFleetState(snapshot) };
}

it("skips idle tree frames but observes selection, confirmation expiry, PR updates and snapshot replacement", () => {
  const { snapshot, state } = fixture();
  const prs = new Map<string, PullRequestSummary>();
  const gate = new FleetRenderGate({ refresh() {}, states: () => new Map(prs) });
  expect(gate.needsFrame(snapshot, state, 0)).toBe(true);
  gate.rendered(snapshot, state, 0);
  expect(gate.needsFrame(snapshot, state, 2_000)).toBe(false);
  expect(gate.needsFrame(snapshot, { ...state, selectedSessionId: undefined }, 2_100)).toBe(true);
  expect(gate.needsFrame({ ...snapshot }, state, 2_100)).toBe(true);
  prs.set("test", { number: 12, state: "open" });
  expect(gate.needsFrame(snapshot, state, 3_000)).toBe(true);
  const confirming = { ...state, quitConfirmation: { expiresAt: 4_000 } };
  gate.rendered(snapshot, confirming, 3_000);
  expect(gate.needsFrame(snapshot, confirming, 3_999)).toBe(false);
  expect(gate.needsFrame(snapshot, confirming, 4_000)).toBe(true);
});

it("invalidates row text on preview, disclosure, selection, PR, name and width changes", () => {
  const { thread, state } = fixture();
  const tree = { key: "project", depth: 1, ancestors: [] };
  const pullRequests = new Map<string, PullRequestSummary>();
  const options = { width: 120, height: 24, home: "/", now: 0, color: false, background: undefined, pullRequests };
  const row = () => renderTreeThread(thread, tree, state, options);
  const first = row();
  expect(row()).toBe(first);
  expect(renderTreeThread(thread, { ...tree, collapsed: true }, state, options)).not.toBe(first);
  expect(renderTreeThread(thread, tree, { ...state, selectedSessionId: undefined }, options)).not.toBe(first);
  pullRequests.set("test", { number: 123, state: "merged" });
  expect(row()).toContain("#123");
  thread.record.name = "Renamed";
  expect(row()).toContain("Renamed");
  options.width = 76;
  expect(row()).not.toContain("#123");
  expect(assistantPreview(thread)).toBe("A useful initial reply.");
  thread.record.latestPreview = "A revised reply.";
  expect(assistantPreview(thread)).toBe("A revised reply.");
  thread.record.latestPreviewKind = "prompt";
  expect(assistantPreview(thread)).toBeNull();
});

it("does not format offscreen picker labels, including those after the selection", () => {
  const hidden = vi.fn(() => "hidden");
  const frame = renderCursorlessPickerFrame([hidden, hidden, () => "shown", "› selected", hidden], ["footer"], 3);
  expect(frame).toBe("shown\n› selected\nfooter");
  expect(hidden).not.toHaveBeenCalled();
});

it("does not reserialize acknowledged lifecycle and reply maps for unchanged frames", async () => {
  const { snapshot, state } = fixture();
  const request = vi.fn(async () => ({}));
  const save = createVisitPreferenceSaver({ request } as never, { replies: {}, lifecycle: {} }, vi.fn());
  await save(state);
  const stringify = vi.spyOn(JSON, "stringify");
  try {
    const next = normalizeState(state, snapshot, 0);
    await save(next);
    expect(stringify.mock.calls.length).toBe(0);
    expect(next.lifecycleWatermarks).toBe(state.lifecycleWatermarks);
    expect(next.replyWatermarks).toBe(state.replyWatermarks);
    expect(request).toHaveBeenCalledOnce();
  } finally { stringify.mockRestore(); }
});
