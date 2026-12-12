import { withBindingAuthority } from "./binding-authority.js";
import { StrigoiArchiveError } from "./strigoi-archive-error.js";
import { assertEvidenceRetainable, evidenceSafety } from "./strigoi-evidence-deletion.js";
import { createHash } from "node:crypto";
import { ValidatedJournal } from "./validated-journal.js";
import { StrigoiSourceJournal, optionalSourceFile, sourceIndex, sourceRevisionKey, type SourceIndex } from "./strigoi-source-journal.js";
import { join } from "node:path";
import { z } from "zod";
import { StrigoiSourceRefSchema, type StrigoiSourceRef } from "../domain/strigoi.js";
import type { StrigoiPacketPort } from "../orchestration/strigoi-ports.js";
import { syncPrivateFile, writeAtomicPrivateFile } from "./atomic-private-file.js";
const digest = (value: string) => createHash("sha256").update(value).digest("hex");
const IndexSchema = z.object({ schemaVersion: z.literal(1), sources: z.array(StrigoiSourceRefSchema), sha256: z.string() }).strict();
/** Evidence index only: it confers no delivery, consumption, lease or controller authority. */
export class StrigoiSourceArchive {
  readonly path: string;
  private readonly baseline: ValidatedJournal<SourceIndex | undefined>;
  private readonly incremental: StrigoiSourceJournal;
  constructor(private readonly directory: string, private readonly packets: StrigoiPacketPort) {
    this.path = join(directory, "orchestration", "strigoi", "sources.json");
    this.incremental = new StrigoiSourceJournal(this.path);
    this.baseline = new ValidatedJournal(this.path, (body) => {
      if (body === "") return undefined;
      try {
        const index = IndexSchema.parse(JSON.parse(body));
        if (index.sha256 !== digest(JSON.stringify(index.sources))) throw new Error("Checksum mismatch");
        return sourceIndex(index.sources);
      } catch { throw new StrigoiArchiveError("STRIGOI_CORRUPT_PINS"); }
    });
  }
  async list(): Promise<StrigoiSourceRef[]> {
    return withBindingAuthority(this.directory, async () => {
      const { base, incremental } = await this.load((index) => index.sources);
      return [...(base?.value ?? []), ...incremental.value];
    });
  }
  /** Live relevance needs membership for a few sessions. Retention needs the complete set. */
  async pins(ids?: readonly string[]): Promise<ReadonlySet<string>> {
    return withBindingAuthority(this.directory, async () => {
      const { retainedSessionIds } = await evidenceSafety(this.directory);
      const { base, incremental } = await this.load(({ pins }) => ids ? ids.filter(id => pins.has(id)) : pins);
      const retained = ids ? ids.filter(id => retainedSessionIds.includes(id)) : retainedSessionIds;
      return new Set([...retained, ...(base?.value ?? []), ...incremental.value]);
    });
  }
  /** Explicit reverification must confirm visible-but-ambiguous index publication too. */
  confirm(): Promise<void> {
    return withBindingAuthority(this.directory, async () => {
      const { base, incremental } = await this.load(() => undefined);
      if (!base) return;
      await syncPrivateFile(this.path); await syncPrivateFile(`${this.path}.initialized`);
      if (await optionalSourceFile(`${this.incremental.path}.head`) !== undefined) await this.incremental.confirm(incremental.head);
    });
  }
  async capture(kind: StrigoiSourceRef["kind"], id: string, value: unknown, sessionIds: string[]): Promise<void> {
    const text = typeof value === "string" ? value : JSON.stringify(value), revision = digest(text);
    const key = sourceRevisionKey({ kind, id, revision });
    const hasRevision = (index: SourceIndex) => index.keys.has(key);
    const exists = await withBindingAuthority(this.directory, async () => {
      await assertEvidenceRetainable(this.directory, sessionIds);
      const { base, incremental } = await this.load(hasRevision);
      if (base?.value || incremental.value) {
        if (base?.value) { await syncPrivateFile(this.path); await syncPrivateFile(`${this.path}.initialized`); }
        if (await optionalSourceFile(`${this.incremental.path}.head`) !== undefined) await this.incremental.confirm(incremental.head);
        return true;
      }
      return false;
    });
    if (exists) return;
    // Immutable copies precede publication, outside our own authority transaction.
    const copies = await this.packets.copy({ kind, id, revision }, text, sessionIds);
    await withBindingAuthority(this.directory, async () => {
      await assertEvidenceRetainable(this.directory, sessionIds);
      const { base, incremental } = await this.load(hasRevision);
      if (!base) {
        await writeAtomicPrivateFile(this.path, JSON.stringify({ schemaVersion: 1, sources: [], sha256: digest("[]") }) + "\n");
        await writeAtomicPrivateFile(`${this.path}.initialized`, "1\n");
      }
      await this.incremental.initialize();
      if (base?.value || incremental.value) { await this.incremental.confirm(incremental.head); return; }
      await this.incremental.append(incremental.head, copies);
    });
  }
  private async load<T>(select: (index: SourceIndex) => T) {
    const base = await this.baseline.readSelected((index) => index && { value: select(index) });
    const marker = await optionalSourceFile(`${this.path}.initialized`);
    if ((base === undefined) !== (marker === undefined)) throw new StrigoiArchiveError("STRIGOI_MISSING_PIN_INDEX");
    const incremental = await this.incremental.load(select);
    if (!base && await optionalSourceFile(`${this.incremental.path}.head`) !== undefined) throw new StrigoiArchiveError("STRIGOI_MISSING_PIN_INDEX");
    return { base, incremental };
  }
}
