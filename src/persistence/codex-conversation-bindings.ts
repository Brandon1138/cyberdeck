import { lstat, readFile, readdir, rm, stat } from "node:fs/promises";
import { lstatSync, readFileSync, readdirSync, statSync, type BigIntStats } from "node:fs";
import { join, resolve } from "node:path";
import { z } from "zod";
import { writeAtomicPrivateFile } from "./atomic-private-file.js";

const SessionId = z.uuid();
const BindingSchema = z.object({
  sessionId: SessionId, nativeSessionId: z.string().min(1), transcriptPath: z.string().min(1),
  cwd: z.string().min(1),
  launchIdentity: z.object({ id: z.string().min(1), textHash: z.string().regex(/^[0-9a-f]{64}$/u).optional() }).strict().optional(),
}).strict();
export type CodexConversationBinding = z.infer<typeof BindingSchema>;

interface Entry { stamp: string; binding: CodexConversationBinding | undefined }
interface View {
  directory: string | undefined;
  files: Map<string, Entry>;
  owners: Map<string, string[]>;
}

interface Lookup {
  binding: CodexConversationBinding | undefined;
  invalid: boolean;
  conflict: boolean;
}

function lookup(view: View, sessionId: string): Lookup {
  const entry = view.files.get(sessionId);
  const binding = entry?.binding;
  return { binding, invalid: entry !== undefined && !binding,
    conflict: !!binding && view.owners.get(binding.nativeSessionId)!.length !== 1 };
}

function parse(contents: string, sessionId: string): CodexConversationBinding | undefined {
  try {
    const result = BindingSchema.safeParse(JSON.parse(contents));
    if (!result.success || result.data.sessionId !== sessionId) return undefined;
    // Object identity distinguishes even a byte-identical replacement during discovery.
    if (result.data.launchIdentity) Object.freeze(result.data.launchIdentity);
    return Object.freeze(result.data);
  } catch { return undefined; }
}

function stamp(info: BigIntStats): string {
  return `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;
}

function fileStamp(info: BigIntStats): string {
  if (!info.isFile()) throw new Error("NATIVE_BINDING_INVALID");
  return stamp(info);
}

function missing(error: NodeJS.ErrnoException): undefined {
  if (error.code !== "ENOENT") throw error;
  return undefined;
}

function sessionIds(names: string[]): string[] {
  return names.filter(name => name.endsWith(".json") && SessionId.safeParse(name.slice(0, -5)).success)
    .map(name => name.slice(0, -5));
}

const MAX_ATTEMPTS = 3;
const CONCURRENCY = 8;

async function forEachFile(ids: string[], visit: (id: string) => Promise<void>): Promise<void> {
  const remaining = ids.values();
  const workers = Array.from({ length: Math.min(ids.length, CONCURRENCY) }, async () => {
    for (const id of remaining) await visit(id);
  });
  // Drain outstanding I/O before retrying a raced scan.
  for (const result of await Promise.allSettled(workers)) if (result.status === "rejected") throw result.reason;
}

/** One generation at a time per state directory, including across broker consumers. */
class BindingDirectory {
  view: View = { directory: undefined, files: new Map(), owners: new Map() };
  private readonly dirty = new Set<string>();
  private reading: Promise<View> | undefined;
  private requested = 0;
  private validated = 0;
  private writes = Promise.resolve();
  private writers = 0;

  constructor(readonly path: string) {}

  mayBeAbsent(id: string): boolean {
    return !this.writers && !this.dirty.has(id) && !this.view.files.has(id);
  }

  async snapshot(): Promise<View> {
    const request = ++this.requested;
    for (;;) {
      while (this.writers) await this.writes;
      const barrier = this.writes;
      this.reading ??= this.refresh().finally(() => { this.reading = undefined; });
      const view = await this.reading;
      // Late joiners cannot trust a sibling stat taken before they arrived. They
      // share the next pass if this one didn't already recheck all stamps.
      if (barrier === this.writes && view === this.view && request <= this.validated) return view;
    }
  }

  write(sessionId: string, operation: () => Promise<void>, allow?: (view: View) => boolean): Promise<boolean> {
    this.writers++;
    const run = this.writes.then(async () => {
      await this.reading?.catch(() => undefined);
      try {
        if (allow && !allow(await this.refresh())) return false;
        // Even a failed parent fsync can have replaced the destination.
        this.dirty.add(sessionId);
        await operation();
        return true;
      } finally { this.writers--; }
    });
    this.writes = run.then(() => {}, () => {});
    return run;
  }

  async current(binding: CodexConversationBinding): Promise<boolean> {
    const view = this.view;
    const entry = view.files.get(binding.sessionId);
    if (entry?.binding !== binding || view.owners.get(binding.nativeSessionId)?.length !== 1) return false;
    const [directory, identity] = await Promise.all([
      stat(this.path, { bigint: true }).then(stamp, missing),
      lstat(join(this.path, binding.sessionId + ".json"), { bigint: true }).then(fileStamp, missing),
    ]);
    if (this.writers || this.dirty.size || directory !== view.directory || view !== this.view) {
      const current = lookup(await this.snapshot(), binding.sessionId);
      return current.binding === binding && !current.conflict;
    }
    return identity === entry.stamp;
  }

  private reuse(id: string, identity: string): Entry | undefined {
    const previous = this.view.files.get(id);
    return !this.dirty.has(id) && previous?.stamp === identity ? previous : undefined;
  }

  private publish(directory: string | undefined, ids: string[], entries: Map<string, Entry>): View {
    // Removing an already-absent session can leave the validated view unchanged.
    this.dirty.clear();
    if (directory === this.view.directory && entries.size === this.view.files.size
      && ids.every(id => entries.get(id) === this.view.files.get(id))) return this.view;
    const files = new Map<string, Entry>(), owners = new Map<string, string[]>();
    // Preserve directory order regardless of read completion order.
    for (const id of ids) {
      const entry = entries.get(id)!;
      files.set(id, entry);
      if (!entry.binding) continue;
      const nativeId = entry.binding.nativeSessionId;
      const sessions = owners.get(nativeId) ?? [];
      sessions.push(id);
      owners.set(nativeId, sessions);
    }
    return this.view = { directory, files, owners };
  }

  private knownIds(directory: string | undefined): string[] | undefined {
    if (directory === undefined) return [];
    if (directory === this.view.directory && !this.dirty.size) return [...this.view.files.keys()];
  }

  private async refresh(): Promise<View> {
    for (let attempt = 0; attempt < MAX_ATTEMPTS; attempt++) {
      const before = this.view;
      try {
        const directory = await stat(this.path, { bigint: true }).then(stamp, missing);
        const ids = this.knownIds(directory) ?? sessionIds(await readdir(this.path));
        const entries = new Map<string, Entry>();
        let through = this.requested;
        let loaded = false;
        await forEachFile(ids, async id => {
          const path = join(this.path, id + ".json");
          const identity = fileStamp(await lstat(path, { bigint: true }));
          const cached = this.reuse(id, identity);
          if (!cached) loaded = true;
          entries.set(id, cached ?? { stamp: identity, binding: parse(await readFile(path, "utf8"), id) });
        });
        // A read may have raced a replacement or an in-place edit to an earlier sibling.
        let changed = false;
        if (loaded) {
          through = this.requested;
          await forEachFile(ids, async id => {
            const info = await lstat(join(this.path, id + ".json"), { bigint: true });
            if (fileStamp(info) !== entries.get(id)!.stamp) changed = true;
          });
        }
        const after = await stat(this.path, { bigint: true }).then(stamp, missing);
        // Synchronous resume may have published a newer version while I/O was pending.
        if (!changed && after === directory && before === this.view) {
          this.validated = through;
          return this.publish(directory, ids, entries);
        }
      } catch (error) { missing(error as NodeJS.ErrnoException); }
    }
    throw new Error("NATIVE_BINDING_UNSTABLE");
  }

  /** Resume cannot await an atomic rewrite. Never authorize from its previous generation. */
  snapshotSync(): View {
    if (this.writers) throw new Error("NATIVE_BINDING_BUSY");
    const directoryStamp = () => {
      const info = statSync(this.path, { bigint: true, throwIfNoEntry: false });
      return info && stamp(info);
    };
    for (let attempt = 0; attempt < MAX_ATTEMPTS; attempt++) {
      try {
        const directory = directoryStamp();
        const ids = this.knownIds(directory) ?? sessionIds(readdirSync(this.path));
        const entries = new Map<string, Entry>();
        let loaded = false;
        for (const id of ids) {
          const path = join(this.path, id + ".json");
          const identity = fileStamp(lstatSync(path, { bigint: true }));
          const cached = this.reuse(id, identity);
          if (!cached) loaded = true;
          entries.set(id, cached ?? { stamp: identity, binding: parse(readFileSync(path, "utf8"), id) });
        }
        if (loaded && ids.some(id => fileStamp(lstatSync(join(this.path, id + ".json"), { bigint: true }))
          !== entries.get(id)!.stamp)) continue;
        if (directoryStamp() === directory) return this.publish(directory, ids, entries);
      } catch (error) { missing(error as NodeJS.ErrnoException); }
    }
    throw new Error("NATIVE_BINDING_UNSTABLE");
  }
}

const directories = new Map<string, WeakRef<BindingDirectory>>();
function sharedDirectory(path: string): BindingDirectory {
  const cached = directories.get(path)?.deref();
  if (cached) return cached;
  for (const [key, ref] of directories) if (!ref.deref()) directories.delete(key);
  const directory = new BindingDirectory(path);
  directories.set(path, new WeakRef(directory));
  return directory;
}

/** Exact provider identity survives restart independently of semantic journal rotation. */
export class CodexConversationBindingStore {
  readonly directory: string;
  private readonly index: BindingDirectory;
  constructor(stateDirectory: string) {
    this.directory = resolve(stateDirectory, "threads", "codex-conversations");
    this.index = sharedDirectory(this.directory);
  }
  private path(sessionId: string): string { return join(this.directory, SessionId.parse(sessionId) + ".json"); }

  async record(binding: CodexConversationBinding): Promise<void> {
    const path = this.path(binding.sessionId), body = JSON.stringify(BindingSchema.parse(binding)) + "\n";
    await this.index.write(binding.sessionId, () => writeAtomicPrivateFile(path, body));
  }

  async remove(sessionId: string): Promise<void> {
    const path = this.path(sessionId);
    await this.index.write(sessionId, () => rm(path, { force: true }));
  }

  /** Inventory and readiness ask for one file at a time. Never scan all owners per row. */
  async read(sessionId: string): Promise<CodexConversationBinding | undefined> {
    const path = this.path(sessionId);
    try {
      const identity = fileStamp(await lstat(path, { bigint: true }));
      const entry = this.index.view.files.get(sessionId);
      return structuredClone(entry?.stamp === identity ? entry.binding : parse(await readFile(path, "utf8"), sessionId));
    } catch (error) { return missing(error as NodeJS.ErrnoException); }
  }

  readSync(sessionId: string): CodexConversationBinding | undefined {
    const path = this.path(sessionId);
    try {
      const identity = fileStamp(lstatSync(path, { bigint: true }));
      const entry = this.index.view.files.get(sessionId);
      return structuredClone(entry?.stamp === identity ? entry.binding : parse(readFileSync(path, "utf8"), sessionId));
    } catch (error) { return missing(error as NodeJS.ErrnoException); }
  }

  async exists(sessionId: string): Promise<boolean> {
    return lstat(this.path(sessionId)).then(() => true, error => { missing(error); return false; });
  }

  async claimants(nativeSessionId: string): Promise<string[]> {
    return [...(await this.index.snapshot()).owners.get(nativeSessionId) ?? []];
  }

  claimantsSync(nativeSessionId: string): string[] {
    return [...this.index.snapshotSync().owners.get(nativeSessionId) ?? []];
  }

  /** Unbound sessions need no directory scan until discovery actually has a candidate. */
  async lookup(sessionId: string): Promise<Lookup> {
    const id = SessionId.parse(sessionId);
    if (this.index.mayBeAbsent(id) && !await this.exists(id) && this.index.mayBeAbsent(id)) {
      return { binding: undefined, invalid: false, conflict: false };
    }
    return lookup(await this.index.snapshot(), id);
  }

  lookupSync(sessionId: string): Lookup {
    const path = this.path(sessionId);
    if (this.index.mayBeAbsent(sessionId) && !lstatSync(path, { throwIfNoEntry: false })) {
      return { binding: undefined, invalid: false, conflict: false };
    }
    return lookup(this.index.snapshotSync(), sessionId);
  }

  canClaimSync(sessionId: string, nativeSessionId: string): boolean {
    const view = this.index.snapshotSync();
    return !view.files.has(SessionId.parse(sessionId)) && !view.owners.has(nativeSessionId);
  }

  current(binding: CodexConversationBinding): Promise<boolean> { return this.index.current(binding); }

  /** Serialize check + persistence across competing discoveries of the same markerless rollout. */
  async claim(match: CodexConversationBinding, previous: CodexConversationBinding | undefined): Promise<Lookup> {
    const candidate = BindingSchema.parse(match);
    const { sessionId, nativeSessionId } = candidate;
    const path = this.path(sessionId), body = JSON.stringify(candidate);
    const written = await this.index.write(sessionId, () => writeAtomicPrivateFile(path, body + "\n"), view => {
      const entry = view.files.get(sessionId);
      return (previous ? entry?.binding === previous : !entry)
        && !view.owners.get(nativeSessionId)?.some(id => id !== sessionId);
    });
    const result = lookup(await this.index.snapshot(), sessionId);
    if (result.invalid || result.conflict) return result;
    // Two simultaneous first reads of the same actor may converge on one identical record.
    if ((written || !previous) && JSON.stringify(result.binding) === body) return result;
    return { ...result, conflict: true };
  }
}
