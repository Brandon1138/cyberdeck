import { randomUUID } from "node:crypto";
import { dirname } from "node:path";
import { link, open, unlink } from "node:fs/promises";
import { ensurePrivateDirectory } from "../../persistence/private-files.js";

export interface GrokConfig {
  id: string;
  cwd: string;
  kind: string | null;
  /** Launch-local identity. The persistent ACP binding survives resume. */
  generation?: number;
  initialInstructionId?: string;
  sandbox: "read-only" | "workspace-write";
  model: string | null;
  effort?: string | null;
  instructions: string | null;
  binding: string;
  mcp: { command: string; args: string[] } | null;
  reply?: { command: string; args: string[] } | null;
}

export function nativeId(id: unknown): string {
  if (typeof id !== "string" || !/^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,255}$/u.test(id)) {
    throw new Error("Grok Build did not supply a valid native session ID");
  }
  return id;
}

export function boundId(config: GrokConfig, input: unknown): string {
  if (!input || typeof input !== "object") throw new Error("Missing Grok binding");
  const b = input as Record<string, unknown>;
  if ((b["effort"] ?? null) !== (config.effort ?? null)) throw new Error("Grok Build effort binding mismatch");
  for (const key of ["id", "cwd", "kind", "model", "sandbox"] as const) {
    if (b[key] !== config[key]) throw new Error("Grok Build session binding mismatch");
  }
  return nativeId(b["nativeSessionId"]);
}

/** Publish a complete, private record once. A duplicate launch cannot replace an older binding. */
export async function publishBinding(config: GrokConfig, sessionId: string): Promise<void> {
  const { binding, id, cwd, kind, model, sandbox } = config;
  const body = JSON.stringify({ id, cwd, kind, model, effort: config.effort ?? null, sandbox, nativeSessionId: nativeId(sessionId) });
  await ensurePrivateDirectory(dirname(binding));
  const pending = binding + "." + randomUUID();
  const file = await open(pending, "wx", 0o600);
  try {
    await file.writeFile(body);
    await file.sync();
    await link(pending, binding);
  } finally {
    await file.close();
    await unlink(pending);
  }
}
