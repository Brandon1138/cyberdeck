import { createHash, type Hash } from "node:crypto";
import type { BigIntStats } from "node:fs";
import { open, stat, type FileHandle } from "node:fs/promises";
import { writeAtomicPrivateBody } from "./atomic-private-file.js";
import { committedFileLines } from "./complete-jsonl-lines.js";
import { openPrivateAppendFile } from "./private-files.js";

const version = (info: BigIntStats): string =>
  `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;

export type JournalSnapshot = Readonly<{ version: string | undefined; committedBytes: number }>;
export class JournalChangedError extends Error {}

function missingFile(error: NodeJS.ErrnoException): undefined {
  if (error.code !== "ENOENT") throw error;
}

async function pathVersion(path: string): Promise<string | undefined> {
  const info = await stat(path, { bigint: true }).catch(missingFile);
  return info && version(info);
}

/** The fold owns its mutable state. Both full and incremental replay use actual disk lines. */
export interface JournalFold<T> {
  initial(): T;
  fold(state: T, line: string, lineNumber: number): void;
  /** Called only for a nonempty unterminated suffix. By default ignore it. */
  tail?(state: T, bytes: Buffer): void;
}

type Projector<T> = JournalFold<T> | ((content: string) => T) | { bytes: (content: Buffer) => T }
  | { lines: (lines: AsyncIterable<string>) => Promise<T> };

interface Projection<T> {
  value: T;
  repair?: JournalSnapshot;
  // Only newline-aligned folds can advance. The hash may include own writes awaiting
  // verification. The value and line count cover only the first projectedBytes bytes.
  progress?: { expected: Hash; projectedBytes: number; lineCount: number };
}

async function matches(file: FileHandle, size: number, expected: Hash): Promise<boolean> {
  // A concurrent same-length prefix edit can be hidden by our write's timestamps.
  // Verify raw bytes (including the suffix) once for an entire batch of own appends.
  const hash = createHash("sha256");
  const buffer = Buffer.allocUnsafe(Math.min(size, 1024 * 1024));
  for (let offset = 0; offset < size;) {
    const { bytesRead } = await file.read(buffer, 0, Math.min(buffer.length, size - offset), offset);
    if (!bytesRead) return false;
    hash.update(buffer.subarray(0, bytesRead));
    offset += bytesRead;
  }
  return hash.digest().equals(expected.copy().digest());
}

/**
 * Every read checks descriptor and path identity, size, mtime and ctime under the append queue.
 * Only a newline-aligned fold may survive our own fsynced, closed append to the exact cached
 * version, with unchanged dev/ino and exact byte growth. Before folding, verify SHA-256 over
 * the complete file against the validated prefix extended with our serialized wire bytes.
 * Any other change, missing file, torn boundary, failed append or mismatch discards progress
 * and requires full validation. Never publish a partial fold or return mutable cache entries.
 */
export class ValidatedJournal<T> {
  private tail = Promise.resolve();
  private cached: { version: string; projection: Projection<T> } | undefined;

  constructor(private readonly path: string, private readonly projector: Projector<T>) {}

  private async project(file?: FileHandle, info?: BigIntStats, prior?: Projection<T>): Promise<Projection<T>> {
    const projector = this.projector;
    if (typeof projector === "function") return { value: projector(file ? await file.readFile("utf8") : "") };
    if ("bytes" in projector) return { value: projector.bytes(file ? await file.readFile() : Buffer.alloc(0)) };
    if ("lines" in projector) return { value: await projector.lines(committedFileLines(file)) };

    const size = Number(info?.size ?? 0);
    if (prior?.progress && file && await matches(file, size, prior.progress.expected)) {
      const progress = prior.progress;
      for await (const line of committedFileLines(file, { offset: progress.projectedBytes })) {
        projector.fold(prior.value, line, ++progress.lineCount);
      }
      progress.projectedBytes = size;
      return prior;
    }

    const value = projector.initial();
    const expected = createHash("sha256");
    let lineCount = 0, tornBytes = 0;
    for await (const line of committedFileLines(file, {
      chunk: bytes => expected.update(bytes),
      tail: bytes => { tornBytes = bytes.length; projector.tail?.(value, bytes); },
    })) projector.fold(value, line, ++lineCount);
    if (tornBytes && info) {
      return { value, repair: Object.freeze({ version: version(info), committedBytes: size - tornBytes }) };
    }
    return { value, progress: { expected, projectedBytes: size, lineCount } };
  }

  read(): Promise<T> {
    return this.readSelected(value => value);
  }

  /** Selectors are trusted, synchronous projection code. Only their cloned result escapes. */
  async readSelected<R>(select: (value: T) => R): Promise<R> {
    return (await this.readSnapshot(select)).value;
  }

  /** Keep the immutable file token separate from the caller's mutable clone. */
  readSnapshot<R>(select: (value: T) => R): Promise<{ value: R; snapshot: JournalSnapshot }> {
    return this.enqueue(async () => {
      for (let attempt = 0; attempt < 3; attempt++) {
        const file = await open(this.path, "r").catch(missingFile);
        if (file === undefined) {
          this.cached = undefined;
          const value = structuredClone(select((await this.project()).value));
          return { value, snapshot: Object.freeze({ version: undefined, committedBytes: 0 }) };
        }
        try {
          const info = await file.stat({ bigint: true });
          const before = version(info);
          const prior = this.cached?.version === before ? this.cached.projection : undefined;
          // A failed or raced partial fold must never be visible, even on a retry.
          this.cached = undefined;
          const size = Number(info.size);
          const projection = prior && (!prior.progress || prior.progress.projectedBytes === size)
            ? prior : await this.project(file, info, prior);
          const after = version(await file.stat({ bigint: true }));
          if (before !== after || after !== await pathVersion(this.path)) continue;
          this.cached = { version: after, projection };
          const snapshot = projection.repair ?? Object.freeze({ version: after, committedBytes: size });
          return { value: structuredClone(select(projection.value)), snapshot };
        } finally { await file.close(); }
      }
      throw new Error("Journal changed during validation");
    });
  }

  /** After temp sync and close. Only cooperating writers are excluded through rename. */
  async assertCurrent(snapshot: JournalSnapshot): Promise<void> {
    if (await pathVersion(this.path) !== snapshot.version) throw new JournalChangedError("Journal changed before publication");
  }

  /** Use only the snapshot selected with the quarantined bytes, even after reentrant reads. */
  repairTail(snapshot: JournalSnapshot): Promise<void> {
    return this.enqueue(async () => {
      const { version: expected, committedBytes } = snapshot;
      if (!expected || snapshot !== this.cached?.projection.repair) {
        throw new JournalChangedError("Journal changed since tail selection");
      }
      this.cached = undefined;
      await writeAtomicPrivateBody(this.path, committedPrefix(this.path, expected, committedBytes),
        () => this.assertCurrent(snapshot));
    });
  }

  async append(record: unknown, snapshot?: JournalSnapshot): Promise<void> {
    // Snapshot the actual wire bytes before waiting on either the queue or filesystem.
    const body = `${JSON.stringify(record)}\n`;
    return this.enqueue(async () => {
      const cached = this.cached;
      this.cached = undefined;
      const handle = await openPrivateAppendFile(this.path);
      let candidate: BigIntStats | undefined;
      try {
        // CAS needs a fresh check after open. Metadata solely for cache reuse stays optional.
        let before: BigIntStats | undefined;
        if (snapshot) {
          before = await handle.stat({ bigint: true });
          const opened = version(before);
          if (before.size !== BigInt(snapshot.committedBytes)
            || (snapshot.version !== undefined && opened !== snapshot.version)
            || opened !== await pathVersion(this.path)) {
            throw new JournalChangedError("Journal changed before append");
          }
        } else if (cached?.projection.progress) before = await handle.stat({ bigint: true }).catch(() => undefined);
        await handle.writeFile(body, "utf8");
        if (before && version(before) === cached?.version) {
          const after = await handle.stat({ bigint: true }).catch(() => undefined);
          if (after && after.dev === before.dev && after.ino === before.ino
            && after.size === before.size + BigInt(Buffer.byteLength(body))) candidate = after;
        }
        await handle.sync();
      } finally { await handle.close(); }
      if (candidate && cached?.projection.progress) {
        cached.projection.progress.expected.update(body);
        this.cached = { version: version(candidate), projection: cached.projection };
      }
    });
  }

  enqueue<R>(work: () => Promise<R>): Promise<R> {
    const operation = this.tail.then(work);
    this.tail = operation.then(() => {}, () => {});
    return operation;
  }
}

/** Stream only the committed bytes selected at validation time. */
async function* committedPrefix(path: string, expected: string, remaining: number): AsyncGenerator<Buffer> {
  const file = await open(path, "r").catch(missingFile);
  if (!file) throw new JournalChangedError("Journal disappeared before tail repair");
  try {
    const info = await file.stat({ bigint: true });
    if (version(info) !== expected) throw new JournalChangedError("Journal changed before tail repair");
    while (remaining > 0) {
      const chunk = Buffer.allocUnsafe(Math.min(remaining, 1024 * 1024));
      const { bytesRead } = await file.read(chunk);
      if (!bytesRead) throw new JournalChangedError("Journal truncated during tail repair");
      yield chunk.subarray(0, bytesRead);
      remaining -= bytesRead;
    }
    if (version(await file.stat({ bigint: true })) !== expected || await pathVersion(path) !== expected) {
      throw new JournalChangedError("Journal changed during tail repair");
    }
  } finally { await file.close(); }
}
