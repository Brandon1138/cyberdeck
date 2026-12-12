import { committedFileLines } from "./complete-jsonl-lines.js";
import { open, stat, type FileHandle } from "node:fs/promises";
import type { BigIntStats } from "node:fs";
import { openPrivateAppendFile } from "./private-files.js";

const version = (info: BigIntStats): string =>
  `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;

/**
 * Cache a validated projection, never authority on a timer. Every read opens the current path
 * and checks descriptor AND path identity. Any external change (including append, same-size
 * rewrite, replacement, truncation or deletion) requires a complete revalidation. An external
 * append cannot safely be treated as append-only: its writer may also have edited the prefix.
 * Reads and our fsynced appends share a queue; failed parsing never publishes a partial cache.
 * Appends invalidate rather than advance: post-write metadata cannot prove that the prefix
 * survived a concurrent same-inode edit. Projections must be structured-cloneable data;
 * readers receive isolated snapshots so they cannot mutate the validated cache.
 */
export class ValidatedJournal<T> {
  private tail = Promise.resolve();
  private cached: { version: string; projection: T } | undefined;
  constructor(private readonly path: string,
    private readonly projector: ((content: string) => T) | { bytes: (content: Buffer) => T }
      | { lines: (lines: AsyncIterable<string>) => Promise<T> }) {}

  private async project(file?: FileHandle): Promise<T> {
    if (typeof this.projector === "object" && "lines" in this.projector) return this.projector.lines(committedFileLines(file));
    const content = file ? await file.readFile() : Buffer.alloc(0);
    return typeof this.projector === "function"
      ? this.projector(content.toString("utf8")) : this.projector.bytes(content);
  }

  read(): Promise<T> {
    return this.readSelected(value => value);
  }

  /** Clone only the selected result while the validated projection is exclusively held. */
  readSelected<R>(select: (value: T) => R): Promise<R> {
    return this.enqueue(async () => {
      for (let attempt = 0; attempt < 3; attempt++) {
        const file = await open(this.path, "r").catch((error: NodeJS.ErrnoException) => {
          if (error.code === "ENOENT") return undefined;
          throw error;
        });
        if (file === undefined) {
          this.cached = undefined;
          return structuredClone(select(await this.project()));
        }
        try {
          const before = version(await file.stat({ bigint: true }));
          const projection = this.cached?.version === before
            ? this.cached.projection
            : await this.project(file);
          const after = version(await file.stat({ bigint: true }));
          const current = await stat(this.path, { bigint: true }).catch((error: NodeJS.ErrnoException) => {
            if (error.code === "ENOENT") return undefined;
            throw error;
          });
          if (before !== after || current === undefined || after !== version(current)) continue;
          this.cached = { version: after, projection };
          return structuredClone(select(projection));
        } finally { await file.close(); }
      }
      throw new Error("Journal changed during validation");
    });
  }

  async append(record: unknown): Promise<void> {
    // Snapshot the actual wire bytes before waiting on either the queue or filesystem.
    const body = `${JSON.stringify(record)}\n`;
    return this.enqueue(async () => {
      // Even an open/write/sync/close failure may leave visible changes. No projection
      // inferred from the caller's object can establish what is now on disk.
      this.cached = undefined;
      const handle = await openPrivateAppendFile(this.path);
      try {
        await handle.writeFile(body, "utf8");
        await handle.sync();
      } finally { await handle.close(); }
    });
  }

  enqueue<R>(work: () => Promise<R>): Promise<R> {
    const operation = this.tail.then(work);
    this.tail = operation.then(() => {}, () => {});
    return operation;
  }
}
