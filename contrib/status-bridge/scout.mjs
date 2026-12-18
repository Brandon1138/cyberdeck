import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { constants } from "node:fs";
import { homedir } from "node:os";
import { open, realpath, stat, lstat } from "node:fs/promises";
import { createConnection } from "node:net";
import { dirname, isAbsolute, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

export const scoutKind = "readme-test-instructions";
export const scoutFailures = Object.freeze([
  "not-armed", "strigoi-not-ready", "egress-not-granted",
  "launch-unconfirmed", "result-unavailable", "observation-timed-out",
]);
export const scoutOutcomes = Object.freeze(["documented", "not-documented", "inconclusive"]);
export const reviewKind = "persistent-footer-review";
export const reviewCommit = "812f5b11ba06ca9d7ab4b35dba21fc964792f0b0";
export const reviewOutcomes = Object.freeze(["typescript-test", "rust-test", "both-tests", "covered", "inconclusive"]);
export const reviewFailures = Object.freeze([...scoutFailures, "actor-not-ready", "checkout-mismatch", "launch-failed"]);
const reviewQuestion = "Do the existing Rust and TypeScript tests cover the Codex persistent-effort composer footer?";
const reviewBrief = {
  objective: reviewQuestion,
  scope: [
    "src/runtime/composer-state.ts", "tests/runtime/composer-state.test.ts", "tests/runtime/replay-digest.test.ts",
    "native/broker/src/runtime/terminal/composer.rs", "native/broker/src/runtime/terminal/tests.rs",
    "native/broker/src/runtime/observe/tests/adapter.rs",
  ],
  questions: [reviewQuestion],
  stopCondition: "Read only the checked-out composer parser and its tests. Do not execute tests, edit files, follow links, or inspect other projects. " +
    "Start FINDING with exactly one code on a line by itself: typescript-test, rust-test, both-tests, covered, or inconclusive. " +
    "Use a gap code only for missing direct test coverage and covered only if both parsers have a direct test. " +
    "Report observed evidence, not assumptions. Do not include secrets.",
  budget: { maxWallClockMs: 90_000 },
};
const runFile = promisify(execFile);
async function pinnedCheckout(cwd) {
  const run = async (...args) => (await runFile("/usr/bin/git", ["--no-optional-locks", "-C", cwd, ...args], {
    timeout: 3000, maxBuffer: 64 * 1024, env: { PATH: "/usr/bin:/bin", GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null" },
  })).stdout.trim();
  return await run("rev-parse", "--show-toplevel") === cwd &&
    await run("rev-parse", "HEAD") === reviewCommit &&
    await run("-c", "core.fsmonitor=false", "status", "--porcelain", "--untracked-files=all", "--ignored") === "";
}
function reviewFromCard(text) {
  const code = /^QUESTION\r?\n[^\r\n]+\r?\n\r?\nVERDICT\r?\n[A-Z_]+\r?\n\r?\nBASIS\r?\ndirect-source\r?\n\r?\nFINDING\r?\n([a-z-]+)(?:\r?\n|$)/.exec(text)?.[1];
  return reviewOutcomes.includes(code) ? code : "inconclusive";
}
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const pause = 1500;
const observationMs = 110_000;
const budgetMs = 90_000;
const question = "Does the root README.md document a command for running the project's tests locally?";
const brief = {
  objective: question,
  scope: ["README.md"],
  questions: [question],
  stopCondition: "Inspect only README.md. Do not execute commands, edit files, or follow links. " +
    "Return SUPPORTED if the file explicitly includes a local test command, REFUTED if inspected and no such command exists, " +
    "or INCONCLUSIVE if you cannot establish either from the file. Do not put credentials in the card.",
  budget: { maxWallClockMs: budgetMs },
};
const failure = (reason) => ({ status: "scout-unavailable", reason });

function connectBroker(socketPath) {
  return (method, params, timeout) => new Promise((resolve, reject) => {
    const socket = createConnection(socketPath);
    const chunks = [];
    let size = 0;
    const finish = (ok, result) => {
      clearTimeout(timer);
      socket.destroy();
      if (ok) resolve(result);
      else reject(new Error("Broker response unavailable"));
    };
    const timer = setTimeout(() => finish(false), timeout);
    socket.once("error", () => finish(false));
    socket.once("end", () => finish(false));
    socket.once("connect", () => socket.write(JSON.stringify({ type: "request", id: 1, method, params }) + "\n"));
    socket.on("data", (chunk) => {
      const newline = chunk.indexOf(10);
      const part = newline < 0 ? chunk : chunk.subarray(0, newline);
      size += part.length;
      if (size > 8 * 1024 * 1024) return finish(false);
      chunks.push(part);
      if (newline < 0) return;
      try {
        const response = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        if (response.type !== "response" || response.id !== 1 || response.ok !== true) return finish(false);
        finish(true, response.result);
      } catch {
        finish(false);
      }
    });
  });
}

function outcomeFromCard(text) {
  const match = /^QUESTION\r?\n[^\r\n]+\r?\n\r?\nVERDICT\r?\n([A-Z_]+)\r?\n\r?\nBASIS\r?\n([a-z-]+)\r?\n\r?\nFINDING\r?\n/.exec(text);
  if (!match) return null;
  if (match[2] !== "direct-source") return "inconclusive";
  if (match[1] === "SUPPORTED") return "documented";
  if (match[1] === "REFUTED") return "not-documented";
  return "inconclusive";
}

function defaultArtifactRoot() {
  const home = homedir();
  const xdg = process.env.XDG_STATE_HOME;
  const state = process.platform === "darwin" ? join(home, "Library", "Application Support", "Cyberdeck")
    : join(xdg && isAbsolute(xdg) ? xdg : join(home, ".local", "state"), "cyberdeck");
  return join(state, "scouts");
}

async function readOwnedCard(artifactRoot, sessionId, reportedPath) {
  const root = await realpath(artifactRoot);
  const expected = join(root, sessionId, "card.md");
  // Stay on the broker's exact owned card, never a path offered by remote input or by Scout prose.
  if (typeof reportedPath !== "string" || await realpath(reportedPath) !== expected ||
      await realpath(dirname(expected)) !== dirname(expected)) return null;
  const fd = await open(expected, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const file = await fd.stat();
    if (!file.isFile() || file.size < 1 || file.size > 4096 ||
        (process.getuid && file.uid !== process.getuid())) return null;
    const buffer = Buffer.alloc(4097);
    const { bytesRead } = await fd.read(buffer, 0, buffer.length, 0);
    return bytesRead === file.size ? buffer.subarray(0, bytesRead).toString("utf8") : null;
  } finally { await fd.close(); }
}

/**
 * Local operator's one-use authorization. The remote request carries only an ID, never a repo,
 * prompt, provider, path, session identity, or approval mode. No fallback to a normal worker.
 */
export async function createScoutRunner({
  socketPath, root, receiptPath, artifactRoot = defaultArtifactRoot(), rpc, clock = Date.now, delay = sleep,
  review, verifyCheckout = pinnedCheckout,
}) {
  if (![socketPath, root, receiptPath, artifactRoot].every((p) => typeof p === "string" && isAbsolute(p))) {
    throw new Error("Set absolute broker socket, approved repository root, and one-use receipt path");
  }
  if (review && (!uuid.test(review.actorSessionId ?? "") ||
      !/^\d{13}-[0-9a-f-]{36}$/.test(review.approvedJobId ?? ""))) {
    throw new Error("Review requires a locally selected workspace actor and an approved job ID");
  }
  const cwd = await realpath(root);
  const parent = await stat(dirname(receiptPath));
  if (!parent.isDirectory() || (parent.mode & 0o077) !== 0 ||
      (process.getuid && parent.uid !== process.getuid())) {
    throw new Error("Keep the one-use receipt in an owner-only directory");
  }
  const call = rpc ?? connectBroker(socketPath);
  return async (jobId) => {
    const bad = (reason, sessionId) => review
      ? { status: "review-unavailable", reason, ...(sessionId ? { sessionId } : {}) }
      : failure(reason);
    if (review && jobId !== review.approvedJobId) return bad("not-armed");
    let actorSessionId;
    try {
      if (await realpath(root) !== cwd || !(await lstat(join(cwd, "README.md"))).isFile()) return bad("not-armed");
    } catch { return bad("not-armed"); }
    if (review) {
      try {
        if (!await verifyCheckout(cwd)) return bad("checkout-mismatch");
      } catch { return bad("checkout-mismatch"); }
      actorSessionId = review.actorSessionId;
      try {
        const actor = await call("agent.actor.describe", { actorSessionId }, 3000);
        if (actor?.actorSessionId !== actorSessionId || actor.familyHolderSessionId !== actorSessionId ||
            actor.status !== "bound" || actor.bound !== true || actor.executionState !== "active" ||
            actor.scope?.kind !== "workspace" || actor.scope.cwd !== cwd ||
            typeof actor.familyKey !== "string" || !actor.familyKey.startsWith("workspace:") ||
            !actor.capabilities?.includes("worker.start")) return bad("actor-not-ready");
      } catch { return bad("actor-not-ready"); }
    } else {
      try {
        const state = await call("strigoi.inspect", {}, 3000);
        actorSessionId = state?.state?.activeBinding?.sessionId;
        if (!["passive", "ready"].includes(state?.readiness) || state.ownership !== "owned" ||
            state.state?.desired !== "enabled" || typeof actorSessionId !== "string" || !uuid.test(actorSessionId)) {
          return bad("strigoi-not-ready");
        }
      } catch { return bad("strigoi-not-ready"); }
    }

    try {
      const approval = await call("scout.egress", { root: cwd }, 3000);
      if (approval?.enabled !== true || approval.root !== cwd || approval.grant?.root !== cwd ||
          approval.grant?.authority !== "operator" || approval.grant?.profile !== "scout" ||
          approval.grant?.provider !== "cursor" || approval.grant?.access !== "read-only") {
        return bad("egress-not-granted");
      }
    } catch { return bad("egress-not-granted"); }

    // The broker's start RPC is not idempotent. Persist a one-use marker before any launch attempt.
    // Even a timeout, interrupted process, or lost receipt must never submit a replacement.
    try {
      const marker = await open(receiptPath, "wx", 0o600);
      try {
        await marker.writeFile(JSON.stringify({ jobId, plannedAt: new Date(clock()).toISOString() }) + "\n");
        await marker.sync();
        const directory = await open(dirname(receiptPath), "r");
        try { await directory.sync(); } finally { await directory.close(); }
      } finally { await marker.close(); }
    } catch { return bad("not-armed"); }

    const name = review ? "501 persistent footer review " + jobId : "501 README test-instructions pilot";
    const expected = (row) => row?.profile === "scout" && row.provider === "cursor" &&
      row.effectiveState?.permissions === "read-only" && row.effectiveState?.leasePolicy === "expire-and-discard";
    let sessionId;
    try {
      const started = await call("agent.worker.start", {
        actorSessionId, cwd, profile: "scout", leasePolicy: "expire-and-discard",
        name, brief: structuredClone(review ? reviewBrief : brief),
      }, 45_000);
      if (typeof started?.sessionId === "string" && uuid.test(started.sessionId) && expected(started)) {
        sessionId = started.sessionId;
      }
    } catch { /* The broker may have accepted the request. Never send it again. */ }
    if (!sessionId && review) {
      // Recover only the exact attempt, never an arbitrary row or a replacement launch.
      try {
        const rows = await call("session.list", {}, 3000);
        const matches = Array.isArray(rows) ? rows.filter((row) =>
          row.name === name && row.cwd === cwd && row.parentSessionId === actorSessionId &&
          typeof row.id === "string" && uuid.test(row.id) && expected(row)) : [];
        if (matches.length === 1) sessionId = matches[0].id;
      } catch { /* Missing evidence does not establish that nothing ran. */ }
    }
    if (!sessionId) return bad("launch-unconfirmed");
    try {
      const marker = await open(receiptPath, constants.O_WRONLY | constants.O_APPEND | constants.O_NOFOLLOW);
      try { await marker.writeFile(JSON.stringify({ sessionId }) + "\n"); await marker.sync(); }
      finally { await marker.close(); }
    } catch { return bad("launch-unconfirmed", sessionId); }

    const deadline = clock() + observationMs;
    for (let attempt = 0; attempt < Math.ceil(observationMs / pause) && clock() < deadline; attempt++) {
      try {
        const s = await call("local.worker.v1.snapshot", { schemaVersion: 1 }, 3000);
        const row = s?.schemaVersion === 1 && s.workers?.find((r) => r.sessionId === sessionId);
        if (row && row.parent?.sessionId !== actorSessionId) return bad("result-unavailable");
        if (row?.lifecycle?.terminal === true) {
          // agent.scout.read shares Strigoi's artifact cursor. The operator path must not advance it.
          const sessions = await call("session.list", {}, 3000);
          const worker = Array.isArray(sessions) && sessions.find((r) => r.id === sessionId);
          if (review && worker?.scout?.launchFailure && expected(worker) &&
              worker.parentSessionId === actorSessionId) return bad("launch-failed", sessionId);
          if (!worker || worker.profile !== "scout" || worker.parentSessionId !== actorSessionId ||
              (review && (!expected(worker) || worker.name !== name || worker.cwd !== cwd)) ||
              worker.scout?.terminalState !== "complete" || worker.scout.reportState !== "complete") {
            return bad("result-unavailable", sessionId);
          }
          const text = await readOwnedCard(artifactRoot, sessionId, worker.scout.reportPath);
          if (review) return text
            ? { status: "review-complete", sessionId, outcome: reviewFromCard(text) }
            : bad("result-unavailable", sessionId);
          const outcome = text && outcomeFromCard(text);
          return outcome ? { status: "scout-complete", outcome } : failure("result-unavailable");
        }
      } catch { return bad("result-unavailable", sessionId); }
      if (clock() < deadline) await delay(pause);
    }
    return bad("observation-timed-out", sessionId);
  };
}
