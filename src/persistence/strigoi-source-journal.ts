import { createHash } from "node:crypto";
import { readFile, stat } from "node:fs/promises";
import { z } from "zod";
import { StrigoiSourceRefSchema, type StrigoiSourceRef } from "../domain/strigoi.js";
import { StrigoiArchiveError } from "./strigoi-archive-error.js";
import { syncPrivateFile, writeAtomicPrivateFile } from "./atomic-private-file.js";
import { ValidatedJournal } from "./validated-journal.js";

const hash = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");
const Entry = z.object({ previous: z.string(), sources: z.array(StrigoiSourceRefSchema).min(1), sha256: z.string() }).strict();
const Head = z.object({ count: z.number().int().nonnegative(), sha256: z.string() }).strict();
const emptyHash = hash([]);
export const sourceRevisionKey = (s: Pick<StrigoiSourceRef, "kind" | "id" | "revision">) => JSON.stringify([s.kind, s.id, s.revision]);
export async function optionalSourceFile(path: string): Promise<string | undefined> {
  return readFile(path, "utf8").catch((e: NodeJS.ErrnoException) => { if (e.code === "ENOENT") return undefined; throw e; });
}
function validateArchivedSources(sources: StrigoiSourceRef[]) {
  if (sources.some((s) => !s.copy || !s.coverageSourceId || !s.sessionIds || s.part === undefined || !s.sha256 || s.text !== undefined)) {
    throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS");
  }
}
export interface SourceIndex { sources: StrigoiSourceRef[]; keys: Set<string>; pins: Set<string> }
export function sourceIndex(sources: StrigoiSourceRef[]): SourceIndex {
  const index: SourceIndex = { sources: [], keys: new Set(), pins: new Set() };
  addSources(index, sources);
  return index;
}
function addSources(index: SourceIndex, sources: StrigoiSourceRef[]) {
  validateArchivedSources(sources);
  for (const source of sources) {
    index.sources.push(source);
    index.keys.add(sourceRevisionKey(source));
    for (const id of source.sessionIds ?? []) index.pins.add(id);
  }
}
interface Projection extends SourceIndex { hashes: string[] }
type JournalHead = z.infer<typeof Head>;
function fold(state: Projection, line: string): void {
  if (!line) return;
  try {
    const entry = Entry.parse(JSON.parse(line));
    if (entry.previous !== (state.hashes.at(-1) ?? emptyHash)
      || entry.sha256 !== hash({ previous: entry.previous, sources: entry.sources })) throw new Error("Invalid chain");
    addSources(state, entry.sources);
    state.hashes.push(entry.sha256);
  } catch { throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS"); }
}

/** A frozen v1 snapshot plus fsynced incremental records. The small durable head detects
 * missing/truncated initialized journals. A valid tail beyond the head is an ambiguous
 * append, conservatively retained and re-synced before any retry reports success.
 * After a local append ValidatedJournal verifies the bytes before reusing prior chain
 * validation. Each new link and the previous durable head must still match before
 * publishing a new head. A torn last record here is corruption, never ignorable. */
export class StrigoiSourceJournal {
  readonly path: string;
  private readonly journal: ValidatedJournal<Projection>;
  constructor(private readonly basePath: string) {
    this.path = `${basePath}l`;
    this.journal = new ValidatedJournal<Projection>(this.path, {
      initial: () => ({ ...sourceIndex([]), hashes: [] }),
      fold,
      tail: () => { throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS"); },
    });
  }
  async load<T>(select: (index: SourceIndex) => T): Promise<{ value: T; head: JournalHead }> {
    const marker = await optionalSourceFile(`${this.basePath}.initialized`);
    const headBody = await optionalSourceFile(`${this.path}.head`);
    const bodyPresent = await optionalSourceFile(`${this.path}.initialized`);
    if ((marker !== undefined && marker !== "1\n" && marker !== "2\n")
      || (bodyPresent !== undefined && bodyPresent !== "1\n")) throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS");
    if (headBody === undefined) {
      if (marker === "2\n" || bodyPresent !== undefined || await this.journalPresent()) throw new StrigoiArchiveError("STRIGOI_MISSING_PIN_INDEX");
      return { value: select(sourceIndex([])), head: { count: 0, sha256: emptyHash } };
    }
    // Missing initialized data must never project as an empty journal.
    if (await optionalSourceFile(`${this.path}.initialized`) === undefined || !await this.journalPresent()) throw new StrigoiArchiveError("STRIGOI_MISSING_PIN_INDEX");
    return this.journal.readSelected((state) => {
      try {
        const head = Head.parse(JSON.parse(headBody));
        if (head.count > state.hashes.length || head.sha256 !== (head.count ? state.hashes[head.count - 1] : emptyHash)) throw new Error("Head mismatch");
      } catch { throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS"); }
      return { value: select(state), head: { count: state.hashes.length, sha256: state.hashes.at(-1) ?? emptyHash } };
    });
  }
  private async journalPresent(): Promise<boolean> {
    try { await stat(this.path); return true; }
    catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return false; throw error; }
  }
  async initialize(): Promise<void> {
    if (await optionalSourceFile(`${this.path}.head`) !== undefined) return;
    // A legacy snapshot/marker may be visible after an earlier ambiguous rename.
    await syncPrivateFile(this.basePath);
    await syncPrivateFile(`${this.basePath}.initialized`);
    await writeAtomicPrivateFile(this.path, "");
    await writeAtomicPrivateFile(`${this.path}.initialized`, "1\n");
    await this.confirm({ count: 0, sha256: emptyHash });
    await writeAtomicPrivateFile(`${this.basePath}.initialized`, "2\n");
  }
  async append(head: JournalHead, sources: StrigoiSourceRef[]): Promise<void> {
    const previous = head.sha256;
    const entry = { previous, sources, sha256: hash({ previous, sources }) };
    await this.journal.append(entry);
    // This append has already fsynced the initialized inode. Only the small head
    // remains to commit; retries of an ambiguous append use confirm() below.
    const validated = await this.load(() => undefined);
    if (validated.head.count !== head.count + 1 || validated.head.sha256 !== entry.sha256) throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS");
    await this.writeHead(validated.head);
  }
  async confirm(head: JournalHead): Promise<void> {
    await syncPrivateFile(this.path);
    await this.writeHead(head);
  }
  private async writeHead(head: JournalHead): Promise<void> {
    await writeAtomicPrivateFile(`${this.path}.head`, JSON.stringify(head) + "\n");
  }
}
