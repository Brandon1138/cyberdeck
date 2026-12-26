import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { z } from "zod";
import { requireProof } from "./strigoi-maintenance.js";

export type ResidentRequest = { sessionId: string; digest: string };

export async function readResidentRequest(sessionId: string, requestId: string,
  input: AsyncIterable<Buffer | string> = process.stdin): Promise<ResidentRequest> {
  requireProof(z.uuid().safeParse(sessionId).success, "A resident session UUID is required");
  requireProof(input !== process.stdin || !process.stdin.isTTY, "Pipe the explicit operator request on stdin");
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of input) {
    const bytes = Buffer.from(chunk);
    size += bytes.length;
    requireProof(size <= 8192, "Operator request too long");
    chunks.push(bytes);
  }
  const quote = new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
  requireProof(quote.trim().length > 0 && !quote.includes("\0"), "Missing explicit operator request");
  // The text is audit context. It confers no authority and never enters process arguments or RPC logs.
  const digest = createHash("sha256").update(JSON.stringify([requestId, sessionId, quote])).digest("hex");
  return { sessionId, digest };
}

function readParent(pid: number): number {
  const text = execFileSync("/bin/ps", ["-p", String(pid), "-o", "uid=,ppid="], {
    timeout: 2000, maxBuffer: 128, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
    env: { LC_ALL: "C", PATH: "/usr/bin:/bin" },
  });
  const result = /^\s*(\d+)\s+(\d+)\s*$/u.exec(text);
  requireProof(result && Number(result[1]) === process.getuid!(), "Resident process owner changed");
  return Number(result[2]);
}

/** A session UUID, environment flag or quote alone cannot select the resident route. */
export function proveResidentLineage(providerPid: number, parent = readParent) {
  function chain() {
    let current = process.pid;
    const visited = new Set<number>([current]);
    for (let depth = 0; depth < 16; depth++) {
      current = parent(current);
      requireProof(Number.isSafeInteger(current) && current > 1 && !visited.has(current),
        "The caller is not a child of the active resident");
      visited.add(current);
      if (current === providerPid) return [...visited].join("/");
    }
    throw new Error("Unproved resident process ancestry");
  }
  requireProof(chain() === chain(), "Resident process lineage changed");
}

export function residentBrokerEnvironment(env: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const allowed = ["PATH", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "TERM", "TMPDIR",
    "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CACHE_HOME"];
  return Object.fromEntries(allowed.filter(key => env[key] !== undefined).map(key => [key, env[key]]));
}
