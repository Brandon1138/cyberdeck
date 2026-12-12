import { DatabaseSync } from "node:sqlite";
import { chmod } from "node:fs/promises";
import { dirname } from "node:path";
import { ensurePrivateDirectory } from "./private-files.js";

/** A SQLite write transaction is an OS-backed lock, released even if its owner crashes. */
export async function tryAcquireFileLock(lockPath: string): Promise<(() => void) | undefined> {
  await ensurePrivateDirectory(dirname(lockPath));
  const lock = new DatabaseSync(lockPath);
  try {
    // Only SQLite opens/closes this inode. Closing a separate POSIX descriptor can release locks.
    await chmod(lockPath, 0o600);
    lock.exec("BEGIN IMMEDIATE");
    return () => lock.close();
  } catch (error) {
    lock.close();
    const code = (error as { errcode?: number }).errcode;
    if (code === 5 || code === 6) return undefined;
    throw error;
  }
}

export async function withJournalExclusivity<T>(path: string, operation: () => Promise<T>): Promise<T> {
  const deadline = Date.now() + 120_000;
  for (;;) {
    const release = await tryAcquireFileLock(`${path}.lock.sqlite`);
    if (release) {
      try { return await operation(); }
      finally { release(); }
    }
    if (Date.now() >= deadline) throw new Error(`Timed out acquiring journal exclusivity for ${path}`);
    // Never use a synchronous busy timeout: the owner may be awaiting I/O in this process.
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}
