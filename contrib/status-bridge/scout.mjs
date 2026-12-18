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
}) {
  if (![socketPath, root, receiptPath, artifactRoot].every((p) => typeof p === "string" && isAbsolute(p))) {
    throw new Error("Set absolute broker socket, approved repository root, and one-use receipt path");
  }
  const cwd = await realpath(root);
  const parent = await stat(dirname(receiptPath));
  if (!parent.isDirectory() || (parent.mode & 0o077) !== 0 ||
      (process.getuid && parent.uid !== process.getuid())) {
    throw new Error("Keep the one-use receipt in an owner-only directory");
  }
  const call = rpc ?? connectBroker(socketPath);
  return async (jobId) => {
    let actorSessionId;
    try {
      if (await realpath(root) !== cwd || !(await lstat(join(cwd, "README.md"))).isFile()) return failure("not-armed");
    } catch { return failure("not-armed"); }
    try {
      const state = await call("strigoi.inspect", {}, 3000);
      actorSessionId = state?.state?.activeBinding?.sessionId;
      if (!["passive", "ready"].includes(state?.readiness) || state.ownership !== "owned" ||
          state.state?.desired !== "enabled" || typeof actorSessionId !== "string" || !uuid.test(actorSessionId)) {
        return failure("strigoi-not-ready");
      }
    } catch { return failure("strigoi-not-ready"); }

    try {
      const approval = await call("scout.egress", { root: cwd }, 3000);
      if (approval?.enabled !== true || approval.root !== cwd || approval.grant?.root !== cwd ||
          approval.grant?.authority !== "operator" || approval.grant?.profile !== "scout" ||
          approval.grant?.provider !== "cursor" || approval.grant?.access !== "read-only") {
        return failure("egress-not-granted");
      }
    } catch { return failure("egress-not-granted"); }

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
    } catch { return failure("not-armed"); }

    let sessionId;
    try {
      const started = await call("agent.worker.start", {
        actorSessionId, cwd, profile: "scout", leasePolicy: "expire-and-discard",
        name: "501 README test-instructions pilot", brief: structuredClone(brief),
      }, 45_000);
      sessionId = started?.sessionId;
      if (typeof sessionId !== "string" || !uuid.test(sessionId) ||
          started.profile !== "scout" || started.provider !== "cursor" ||
          started.effectiveState?.permissions !== "read-only" ||
          started.effectiveState?.leasePolicy !== "expire-and-discard") return failure("launch-unconfirmed");
      const marker = await open(receiptPath, "a");
      try { await marker.writeFile(JSON.stringify({ sessionId }) + "\n"); await marker.sync(); }
      finally { await marker.close(); }
    } catch { return failure("launch-unconfirmed"); }

    const deadline = clock() + observationMs;
    for (let attempt = 0; attempt < Math.ceil(observationMs / pause) && clock() < deadline; attempt++) {
      try {
        const s = await call("local.worker.v1.snapshot", { schemaVersion: 1 }, 3000);
        const row = s?.schemaVersion === 1 && s.workers?.find((r) => r.sessionId === sessionId);
        if (row && row.parent?.sessionId !== actorSessionId) return failure("result-unavailable");
        if (row?.lifecycle?.terminal === true) {
          // agent.scout.read shares Strigoi's artifact cursor. The operator path must not advance it.
          const sessions = await call("session.list", {}, 3000);
          const worker = Array.isArray(sessions) && sessions.find((r) => r.id === sessionId);
          if (!worker || worker.profile !== "scout" || worker.parentSessionId !== actorSessionId ||
              worker.scout?.terminalState !== "complete" || worker.scout.reportState !== "complete") {
            return failure("result-unavailable");
          }
          const text = await readOwnedCard(artifactRoot, sessionId, worker.scout.reportPath);
          const outcome = text && outcomeFromCard(text);
          return outcome ? { status: "scout-complete", outcome } : failure("result-unavailable");
        }
      } catch { return failure("result-unavailable"); }
      if (clock() < deadline) await delay(pause);
    }
    return failure("observation-timed-out");
  };
}
