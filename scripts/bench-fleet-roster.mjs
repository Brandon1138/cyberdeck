// pnpm build in each checkout, then run this same script against each build:
// node --expose-gc scripts/bench-fleet-roster.mjs /path/to/checkout
import { createHash } from "node:crypto";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

// For a separate allocation estimate, run with --trace-gc-nvp and sum V8's
// allocated= bytes between markers, including the closing collection.
const tracing = process.execArgv.includes("--trace-gc-nvp");
const load = path => import(pathToFileURL(resolve(process.argv[2] ?? ".", "dist", path)));
const { treeThread } = await load("tests/fixtures/fleet-hierarchy.js");
const { createFleetState, threadStatus } = await load("src/client/fleet/transport.js");
const { orderedThreads, fleetListRows } = await load("src/client/fleet/list-rows.js");
const { currentSessionRows } = await load("src/client/fleet/current-sessions.js");

function roster(count, roots) {
  // Keep the 1,024-session control identical to the 32-project case except for registration.
  const paths = Array.from({ length: roots || 32 }, (_, i) => `/projects/repo-${i}`);
  const threads = Array.from({ length: count }, (_, i) => {
    const root = paths[i % paths.length];
    const cwd = i % 5 !== 0 ? `${root}/src/app` : `/other/job-${i}`;
    const kind = i % 16 === 0 ? "orchestrator" : "worker";
    const status = ["working", "exited", "idle", "blocked-modal", "unknown"][i % 5];
    const thread = treeThread(`session-${i}`, status, { kind, cwd });
    if (i % 7 === 0) thread.record.projectRoot = root;
    if (i % 11 === 0) thread.record.pinned = true;
    return thread;
  });
  const snapshot = { currentLayout: "sessions", threads, projects: paths.slice(0, roots) };
  const state = createFleetState(snapshot);
  for (let i = 0; i < count; i += 13) state.replyWatermarks[threads[i].record.id].latest = "Reply";
  return { snapshot, state };
}

function measure(read, iterations) {
  for (let i = 0; i < 5; i++) read();
  global.gc();
  if (tracing) console.log("begin", iterations);
  const cpu = process.cpuUsage();
  const start = performance.now();
  let result;
  for (let i = 0; i < iterations; i++) result = read();
  const elapsed = performance.now() - start;
  const usage = process.cpuUsage(cpu);
  if (tracing) {
    global.gc();
    console.log("end");
  }
  return {
    wallMs: +(elapsed / iterations).toFixed(4),
    cpuMs: +((usage.user + usage.system) / 1000 / iterations).toFixed(4),
    digest: createHash("sha256").update(JSON.stringify(result)).digest("hex"),
  };
}

// Two independent query patterns. No renderer, transport or provider.
for (const [threads, projects, iterations] of [[64, 4, 500], [1024, 0, 40], [1024, 32, 40], [4096, 128, 10]]) {
  const { snapshot, state } = roster(threads, projects);
  const live = measure(() => [orderedThreads(snapshot), fleetListRows(snapshot, state)], iterations);
  const views = measure(() => [
    snapshot.threads.map(threadStatus),
    ...["live", "unread", "history"].map(listView => currentSessionRows(snapshot, { ...state, listView })),
  ], iterations);
  console.log(JSON.stringify({ threads, projects, iterations, live, views }));
}
