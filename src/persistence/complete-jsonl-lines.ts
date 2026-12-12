import { open, type FileHandle } from "node:fs/promises";

/** Stream only newline-committed records. An unterminated final write is never authority. */
export async function* completeJsonlLines(path: string): AsyncGenerator<string> {
  const file = await open(path, "r").catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return undefined;
    throw error;
  });
  if (file === undefined) return;
  try { yield* committedFileLines(file); }
  finally { await file.close(); }
}

/** The caller retains the descriptor so it can verify file identity after replay. */
export async function* committedFileLines(file: FileHandle | undefined, options: {
  offset?: number;
  chunk?: (bytes: Buffer) => void;
  tail?: (bytes: Buffer) => void;
} = {}): AsyncGenerator<string> {
  if (!file) return;
  let offset = options.offset ?? 0;
  let fragments: Buffer[] = [];
  for (;;) {
    const chunk = Buffer.allocUnsafe(64 * 1024);
    const { bytesRead } = await file.read(chunk, 0, chunk.length, offset);
    if (!bytesRead) break;
    offset += bytesRead;
    const buffer = chunk.subarray(0, bytesRead);
    options.chunk?.(buffer);
    let start = 0;
    let newline: number;
    while ((newline = buffer.indexOf(10, start)) !== -1) {
      const last = buffer.subarray(start, newline);
      yield fragments.length ? Buffer.concat([...fragments, last]).toString("utf8") : last.toString("utf8");
      fragments = [];
      start = newline + 1;
    }
    if (start < buffer.length) fragments.push(buffer.subarray(start));
  }
  if (fragments.length) options.tail?.(Buffer.concat(fragments));
}
