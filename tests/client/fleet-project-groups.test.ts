import { expect, it, vi } from "vitest";
import { FOLDER_THREAD_CAP, UNREGISTERED_SECTION_KEY } from "../../src/client/fleet/constants.js";
import { groupThreads } from "../../src/client/fleet/list-groups.js";
import { fleetListRows } from "../../src/client/fleet/list-rows.js";
import { FLEET_ORCS_KEY, OTHER_WORKERS_KEY, sessionTree } from "../../src/client/fleet/session-tree.js";
import type { FleetSnapshot, FleetThread } from "../../src/client/fleet/state.js";
import { createFleetState, threadStatus } from "../../src/client/fleet/transport.js";
import { treeThread } from "../fixtures/fleet-hierarchy.js";

const ids = (threads: FleetThread[]) => threads.map(t => t.record.id);
const tree = (snapshot: FleetSnapshot) => sessionTree(snapshot)
  .filter(group => group.nodes.length)
  .map(group => [group.key, ids(group.nodes.map(node => node.thread))]);

it("uses the longest registered ancestor, trying the worktree's repository before its cwd", () => {
  const worker = (id: string, cwd: string, repositoryPath?: string) => {
    const thread = treeThread(id, "idle", { cwd });
    if (repositoryPath) thread.record.workspace = {
      repositoryPath, branch: "topic", baseRef: "main", provisioning: "cyberdeck-provisioned", writableRoots: [],
    };
    return thread;
  };
  const snapshot = {
    projects: ["/repo/lib", "/repo", "/repo/lib", "/empty"],
    threads: [
      worker("exact", "/repo"), worker("near", "/repo/library"), worker("sibling", "/repo-two"),
      worker("nested", "/repo/lib/src"), worker("worktree", "/repo/tmp", "/repo/lib"),
      worker("fallback", "/repo/lib/other", "/unregistered"),
    ],
  };
  expect(groupThreads(snapshot).map(g => [g.cwd, ids(g.threads)])).toEqual([
    ["/empty", []], ["/repo", ["exact", "near"]], ["/repo/lib", ["nested", "worktree", "fallback"]],
    [UNREGISTERED_SECTION_KEY, ["sibling"]],
  ]);
  expect(tree(snapshot)).toEqual([
    ["/repo", ["exact", "near"]], ["/repo/lib", ["fallback", "nested", "worktree"]],
    [OTHER_WORKERS_KEY, ["sibling"]],
  ]);
});

it("keeps explicit placements separate from inferred roots and refreshes the registry per snapshot", () => {
  const cwd = "/repo/lib/src";
  const orc = treeThread("orc", "idle", { kind: "orchestrator", cwd });
  orc.record.orchestratorScope = "fleet";
  orc.record.projectRoot = "/repo/lib";
  const standalone = treeThread("standalone", "idle", { cwd });
  standalone.record.projectRoot = null;
  const threads = [orc, standalone, treeThread("inferred", "idle", { cwd })];
  expect(tree({ threads, projects: ["/repo"] })).toEqual([
    ["/repo", ["inferred"]], ["/repo/lib", ["orc"]], [OTHER_WORKERS_KEY, ["standalone"]],
  ]);
  expect(tree({ threads, projects: ["/repo", "/repo/lib"] })).toEqual([
    ["/repo/lib", ["orc", "inferred"]], [OTHER_WORKERS_KEY, ["standalone"]],
  ]);
  orc.record.projectRoot = null;
  expect(tree({ threads, projects: [] })).toEqual([
    [FLEET_ORCS_KEY, ["orc"]], [OTHER_WORKERS_KEY, ["inferred", "standalone"]],
  ]);
  expect(groupThreads({ threads }).map(g => g.cwd)).toEqual([cwd]);
  expect(groupThreads({ threads, projects: [] }).map(g => g.cwd)).toEqual([UNREGISTERED_SECTION_KEY]);
});

it("preserves pinned order and the history boundary as a live worker exits", () => {
  const cwd = "/repo/subdir";
  const history = Array.from({ length: FOLDER_THREAD_CAP }, (_, i) => treeThread(String(i), "exited", { cwd }));
  const live = treeThread("live", "working", { cwd });
  const snapshot = { threads: [live, ...history], projects: ["/repo"] };
  const state = createFleetState(snapshot);
  const rows = (listView: "live" | "history") => fleetListRows(snapshot, { ...state, listView });
  expect(rows("live").filter(r => r.kind === "thread").map(r => threadStatus(r.thread))).toEqual(["Working"]);
  expect(rows("history").some(r => r.kind === "show-more")).toBe(false);
  const stopped = treeThread("live", "exited", { cwd });
  stopped.record.pinned = true;
  snapshot.threads = [...history, stopped];
  expect(rows("live").some(r => r.kind === "thread")).toBe(false);
  const page = rows("history");
  expect(page.filter(r => r.kind === "thread").map(r => r.thread.record.id))
    .toEqual(["live", ...ids(history.slice(0, -1))]);
  expect(page.find(r => r.kind === "show-more")).toMatchObject({ cwd: "/repo", hiddenCount: 1 });
});

it("reads the registered roots once for a tree regardless of the number of unmatched rows", () => {
  const projects = ["/one", "/two"];
  const scans = vi.spyOn(projects, Symbol.iterator);
  const threads = Array.from({ length: 64 }, (_, i) => treeThread(String(i)));
  expect(sessionTree({ threads, projects }).at(-1)?.nodes).toHaveLength(threads.length);
  expect(scans).toHaveBeenCalledTimes(1);
});
