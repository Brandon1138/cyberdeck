import { lstat } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { tryAcquireFileLock } from "../src/persistence/journal-exclusivity.js";
import { SessionStore } from "../src/persistence/session-store.js";

/** Offline only. Require an explicit existing state directory, never default to operator state. */
export async function compactSessionCatalog(directory: string) {
  const root = resolve(directory);
  const store = new SessionStore(root);
  if (!(await lstat(join(root, "sessions"))).isDirectory() || !(await lstat(store.path)).isFile()) {
    throw new Error("Expected a regular sessions/catalog.jsonl in the state directory");
  }
  const release = await tryAcquireFileLock(join(root, "broker.lock.sqlite"));
  if (!release) throw new Error("Broker lock held. Stop the broker before compacting the session catalog.");
  try {
    return await store.compactCurrentCatalog();
  } finally { release(); }
}

async function main(args: string[]) {
  const [flag, directory] = args;
  if (args.length !== 2 || flag !== "--state-dir" || !directory?.trim()) {
    throw new Error("Usage: node --import tsx scripts/compact-session-catalog.ts --state-dir <state-directory>");
  }
  const { before, after } = await compactSessionCatalog(directory);
  console.log(`Before: ${before.lines} lines, ${before.bytes} bytes`);
  console.log(`After:  ${after.lines} lines, ${after.bytes} bytes`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  main(process.argv.slice(2)).catch(error => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}
