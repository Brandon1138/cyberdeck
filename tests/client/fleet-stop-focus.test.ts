import { EventEmitter } from "node:events";
import { stripVTControlCharacters } from "node:util";
import { expect, it, vi } from "vitest";
import { createFleetState, runFleet, transitionFleet, type FleetSnapshot, type FleetState } from "../../src/client/fleet.js";
import { withFleetPreparation } from "../../src/client/fleet/frame-cache.js";
import { fleetListRows, focusedListRowIndex, visibleNeighborAfterDelete } from "../../src/client/fleet/list-rows.js";
import { normalizeState } from "../../src/client/fleet/normalize.js";
import { prepareFleetFrame } from "../../src/client/fleet/prepare-frame.js";
import { hierarchyFixture, treeThread, TREE_NOW } from "../fixtures/fleet-hierarchy.js";

const now = Date.parse(TREE_NOW);
const options = { width: 110, height: 36, color: false, home: "/", now, background: undefined, pullRequests: new Map() };

function stopped(snapshot: FleetSnapshot, id: string): FleetSnapshot {
  return { ...snapshot, threads: snapshot.threads.map(thread => thread.record.id !== id ? thread : {
    ...thread, runtimePresence: "absent", workerTruth: { ...thread.workerTruth!, state: "stopped", terminal: true },
    record: { ...thread.record, executionState: "cancelled", attentionState: "stopped", exitCode: 0 },
  }) };
}

function ids(snapshot: FleetSnapshot, state: FleetState) {
  return fleetListRows(snapshot, state).flatMap(row => row.kind === "thread" ? [row.thread.record.id] : []);
}

it.each(["Browser verification", "Executive", "Parking Orc"])("stops %s in place without opening the historical roster", id => {
  const before = hierarchyFixture();
  const initial = { ...createFleetState(before), selectedSessionId: id };
  const request = transitionFleet(initial, before, "ctrl+x", now);
  expect(request.action).toEqual({ type: "stop", sessionId: id });
  const after = stopped(before, id);
  const frame = prepareFleetFrame(after, request.state, options);
  expect(frame.state.listView).toBe("live");
  expect(frame.state.selectedSessionId).toBe(id);
  expect(ids(after, frame.state)).toEqual(ids(before, initial));
  expect(frame.body).toContain("[Live]");
  expect(frame.body).not.toContain("retired-orc-");
  expect(frame.body.split("\n").find(line => line.includes(id))).toContain("Stopped");
  expect(frame.body).not.toMatch(/Stopping (thread|orchestrator)/);
  const confirm = transitionFleet(frame.state, after, "ctrl+x", now + 1);
  expect(confirm.action).toBeUndefined();
  expect(confirm.state.deleteConfirmation?.sessionId).toBe(id);
  expect(transitionFleet(confirm.state, after, "ctrl+x", now + 2).action).toEqual({ type: "delete", sessionId: id });
});

it("drops only the stopped row when focus moves, even within a cached frame", () => {
  const before = hierarchyFixture();
  const id = "Browser verification";
  const request = transitionFleet({ ...createFleetState(before), selectedSessionId: id }, before, "ctrl+x", now);
  const after = stopped(before, id);
  const focused = normalizeState(request.state, after, now);
  const away = transitionFleet(focused, after, "up", now).state;
  expect(away.selectedSessionId).toBe("Parking Orc");
  withFleetPreparation(() => {
    expect(ids(after, focused)).toContain(id);
    expect(ids(after, away)).toEqual(ids(before, request.state).filter(other => other !== id));
  });
  const next = transitionFleet(away, after, "ctrl+x", now);
  expect(next.action).toEqual({ type: "stop", sessionId: "Parking Orc" });
  expect(next.state.deleteConfirmation).toBeUndefined();
});

it("keeps a filtered, scrolled Live list steady while the stop completes", () => {
  const before: FleetSnapshot = { currentLayout: "sessions", projects: ["/projects/parking"], threads: [
    ...Array.from({ length: 60 }, (_, i) => treeThread(`worker-${100 + i}`)),
    treeThread("other project", "working", { cwd: "/elsewhere" }),
    treeThread("old", "exited"),
  ] };
  const id = "worker-130";
  const initial = { ...createFleetState(before), selectedSessionId: id, projectFilter: "/projects/parking", threadListScrollOffset: 29 };
  const request = transitionFleet(initial, before, "ctrl+x", now);
  const after = stopped(before, id);
  const frame = prepareFleetFrame(after, request.state, { ...options, height: 22 });
  expect(frame.state.threadListScrollOffset).toBe(initial.threadListScrollOffset);
  expect(frame.state.projectFilter).toBe(initial.projectFilter);
  expect(focusedListRowIndex(fleetListRows(after, frame.state), frame.state))
    .toBe(focusedListRowIndex(fleetListRows(before, initial), initial));
  expect(ids(after, frame.state)).toEqual(ids(before, initial));
});

it("releases a pending stop on structural focus and leaves passive exits in History", () => {
  const before = hierarchyFixture();
  const id = "Executive";
  const request = transitionFleet({ ...createFleetState(before), selectedSessionId: id }, before, "ctrl+x", now);
  const pending = prepareFleetFrame(before, request.state, options);
  expect(pending.body).toContain("Stopping orchestrator");
  const moved = transitionFleet(pending.state, before, "home", now).state;
  const after = stopped(before, id);
  const delivered = normalizeState(moved, after, now + 1);
  expect(delivered.stopAcknowledgement).toBeUndefined();
  expect(delivered.focusedViewControl).toBe("live");
  expect(ids(after, delivered)).not.toContain(id);
  expect(transitionFleet(delivered, after, "ctrl+x", now + 2).action).toBeUndefined();
  expect(ids(after, createFleetState(after))).not.toContain(id);
});

it("keeps the chosen tab when stopping an unread conversation", () => {
  const before: FleetSnapshot = { currentLayout: "sessions", threads: [treeThread("chosen"), treeThread("other")] };
  const initial = createFleetState(before);
  const updated = { ...before, threads: before.threads.map(t => t.record.id === "chosen" ? {
    ...t, workerTruth: { ...t.workerTruth!, canonicalTurns: 1, completedTurns: 1 },
    record: { ...t.record, latestPreviewKind: "assistant" as const, latestPreview: "Result",
      meaningfulUpdatedAt: new Date(now + 1000).toISOString() },
  } : t) };
  const unread = normalizeState({ ...initial, listView: "unread", selectedSessionId: "chosen" }, updated, now);
  expect(ids(updated, unread)).toEqual(["chosen"]);
  const request = transitionFleet(unread, updated, "ctrl+x", now);
  expect(request.action).toEqual({ type: "stop", sessionId: "chosen" });
  const after = stopped(updated, "chosen");
  const result = normalizeState(request.state, after, now + 1);
  expect(result.listView).toBe("unread");
  expect(ids(after, result)).toEqual(["chosen"]);
});

it("skips vanished and newly arriving neighbours after deleting the last visible row", () => {
  const before: FleetSnapshot = { currentLayout: "sessions", threads: [
    treeThread("a"), treeThread("b", "exited"), treeThread("c", "stopped"),
  ] };
  const state = { ...createFleetState(before), selectedSessionId: "c", stopAcknowledgement: { sessionId: "c" } };
  const changed = { ...before, threads: [treeThread("a"), treeThread("b", "exited"), treeThread("d")] };
  expect(visibleNeighborAfterDelete(before, changed, state, "c")).toBe("a");
  expect(visibleNeighborAfterDelete(before, { ...before, threads: [treeThread("d")] }, state, "c")).toBeUndefined();
});

it.each(["worker", "orchestrator"] as const)("keeps the session tree on screen through the %s Ctrl+X sequence", async kind => {
  class Input extends EventEmitter { isTTY = true; setRawMode() {} }
  const input = new Input(), signals = new EventEmitter(), writes: string[] = [];
  let snapshot: FleetSnapshot = { currentLayout: "sessions", projects: ["/projects/parking"], threads: [
    treeThread("A selected", "idle", { kind }), treeThread("B hidden", "exited", { kind }), treeThread("C next", "idle", { kind }),
  ] };
  let version = 1;
  const request = vi.fn(async (method: string, params: { sessionId?: string }) => {
    if (method === "fleet.snapshot") return { kind: "full", snapshot, version: "v-" + version };
    if (method === "session.stopOne") {
      snapshot = stopped(snapshot, params.sessionId!);
      version++;
      return { stopped: true };
    }
    if (method === "session.delete") {
      snapshot = { ...snapshot, threads: snapshot.threads.filter(t => t.record.id !== params.sessionId) };
      version++;
      return { deleted: true };
    }
    if (method === "session.list") return snapshot.threads.map(t => t.record);
    if (method === "fleet.preferences" || method === "fleet.folderDispositions") return {};
    if (method === "fleet.nvimLayout") return false;
    throw Object.assign(new Error(method), { code: "METHOD_NOT_FOUND" });
  });
  const client = { fleetProjection: true, request, onFrame: () => () => {}, onClose: () => () => {},
    sendFrame() {}, close() {} };
  const output = { isTTY: false, columns: 120, rows: 32, write(chunk: string | Uint8Array) {
    writes.push(stripVTControlCharacters(Buffer.from(chunk).toString()));
  } };
  const running = runFleet(client as never, input, output, signals);
  const press = () => input.emit("data", Buffer.from([0x18]));
  try {
    await vi.waitFor(() => expect(writes.join("")).toMatch(/▌.*A selected.*Idle/));
    writes.length = 0;
    press();
    await vi.waitFor(() => expect(writes.join("")).toMatch(/▌.*A selected.*Stopped/));
    expect(request).toHaveBeenCalledWith("session.stopOne", { sessionId: "A selected" });
    expect(request).not.toHaveBeenCalledWith("session.delete", expect.anything());
    expect(writes.join("")).not.toContain("[History]");
    expect(writes.join("")).not.toContain("B hidden");
    press();
    await vi.waitFor(() => expect(writes.join("")).toContain("press ctrl+x again"));
    press();
    await vi.waitFor(() => expect(writes.join("")).toContain("Deleted thread"));
    expect(request).toHaveBeenCalledWith("session.delete", { sessionId: "A selected" });
    expect(request.mock.calls.filter(([method]) => method.startsWith("session.")).map(([method]) => method))
      .toEqual(["session.stopOne", "session.delete"]);
    expect(writes.join("")).toMatch(/▌.*C next.*Idle/);
    expect(writes.join("")).not.toContain("[History]");
  } finally {
    signals.emit("SIGTERM");
    await running;
  }
});
