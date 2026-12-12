import type { EvidenceReferenceGuard } from "./strigoi-evidence-deletion.js";
import { join } from "node:path";
import { InstructionRecordSchema, effectiveInstruction, instructionSessionIds, type InstructionRecord } from "../domain/instruction.js";
import { NativeInstructionIndex, type InstructionQuery } from "./native-instruction-index.js";
import { ValidatedJournal, type JournalFold } from "./validated-journal.js";
import { withBindingAuthority } from "./binding-authority.js";

interface Projection {
  unsettled: Set<string>;
  latest: Map<string, InstructionRecord>;
  targets: Map<string, Set<string>>;
  order: Map<string, number>;
}

/** Append-only instruction snapshots. Latest record per id is the current mailbox state. */
export class InstructionStore {
  readonly path: string;
  private tail: Promise<unknown> = Promise.resolve();
  private readonly journal: ValidatedJournal<Projection>;
  private fallback: ValidatedJournal<Projection> | undefined;
  private readonly native: NativeInstructionIndex | undefined;

  constructor(private readonly stateDirectory: string, private readonly capture?: (record: InstructionRecord) => Promise<void>, private readonly withReferences?: EvidenceReferenceGuard) {
    this.path = join(stateDirectory, "orchestration", "instructions.jsonl");
    if (process.env.CYBERDECK_INSTRUCTION_INDEX === "rust") this.native = new NativeInstructionIndex(this.path);
    // Notification recovery reads this mailbox once per controller. Replaying the entire journal
    // for every read made broker startup exceed its readiness deadline on ordinary history.
    // The shared cache checks file identity on every read, including other writers and replacement.
    this.journal = new ValidatedJournal(this.path, instructionProjector);
  }

  put(record: InstructionRecord): Promise<void> {
    const parsed = InstructionRecordSchema.parse(record);
    // Activation and resident delivery already own authority. Never reserve a writer
    // behind which that owner could wait while this writer waits for authority.
    return withBindingAuthority(this.stateDirectory, () => {
      const work = this.tail.catch(() => {}).then(async () => {
        const prior = await this.get(parsed.id);
        validateContinuation(prior, parsed);
        const commit = async () => { await this.journal.append(parsed); await this.capture?.(parsed); };
        if (this.withReferences) await this.withReferences(instructionSessionIds(parsed), commit);
        else await commit();
      });
      this.tail = work; return work;
    });
  }

  async list(targetSessionId?: string): Promise<InstructionRecord[]> {
    return this.query(targetSessionId === undefined ? "all" : { target: targetSessionId });
  }

  listUnsettled(): Promise<InstructionRecord[]> { return this.query("unsettled"); }

  async get(id: string): Promise<InstructionRecord | undefined> {
    return (await this.query({ id }))[0];
  }

  close(): void { this.native?.close(); }

  private async query(query: InstructionQuery): Promise<InstructionRecord[]> {
    const select = ({ latest, targets, unsettled, order }: Projection) => {
      // A continuation can join an existing target after newer instructions.
      // Keep original mailbox order even across removal and reinsertion.
      if (query === "all") return [...latest.values()];
      if (query === "unsettled" || "target" in query) {
        const ids = query === "unsettled" ? unsettled : targets.get(query.target) ?? [];
        return [...ids].sort((a, b) => order.get(a)! - order.get(b)!).map(id => latest.get(id)!);
      }
      const row = latest.get(query.id);
      return row ? [row] : [];
    };
    const native = this.native;
    if (!native) return this.journal.readSelected(select);
    return this.journal.enqueue(async () => {
      const rows = await native.read(query);
      if (rows !== undefined) {
        this.fallback = undefined;
        return rows;
      }
      this.fallback ??= new ValidatedJournal(this.path, instructionProjector);
      return this.fallback.readSelected(select);
    });
  }
}

const instructionProjector: JournalFold<Projection> = {
  initial: () => ({ latest: new Map(), targets: new Map(), unsettled: new Set(), order: new Map() }),
  fold({ latest, targets, unsettled, order }, line) {
    if (!line.trim()) return;
    const record = InstructionRecordSchema.parse(JSON.parse(line));
    const { id, targetSessionId } = record;
    const prior = latest.get(id);
    validateContinuation(prior, record);
    if (!prior) order.set(id, latest.size);
    latest.set(id, record);
    if (["completed", "cancelled", "undelivered"].includes(record.status)) unsettled.delete(id);
    else unsettled.add(id);

    const effective = effectiveInstruction(record).targetSessionId;
    const previous = prior && effectiveInstruction(prior).targetSessionId;
    if (previous && previous !== targetSessionId && previous !== effective) {
      const bucket = targets.get(previous)!;
      bucket.delete(id);
      if (!bucket.size) targets.delete(previous);
    }
    for (const target of effective === targetSessionId ? [effective] : [targetSessionId, effective]) {
      const bucket = targets.get(target);
      if (bucket) bucket.add(id);
      else targets.set(target, new Set([id]));
    }
  },
};

function validateContinuation(prior: InstructionRecord | undefined, record: InstructionRecord): void {
  for (const receipt of record.continuations ?? []) {
    if (receipt.instructionId !== record.id || receipt.originalActorSessionId !== record.actorSessionId
      || receipt.originalTargetSessionId !== record.targetSessionId) throw new Error("INSTRUCTION_CONTINUATION_IDENTITY_MISMATCH");
    if (!record.logicalRecipient && receipt.effectiveTargetSessionId !== record.targetSessionId) throw new Error("INSTRUCTION_EXPLICIT_TARGET_IMMUTABLE");
  }
  if (!prior) return;
  for (const key of ["actorSessionId", "targetSessionId", "senderSessionId", "message", "messageId", "logicalRecipient", "workflowRunId", "createdAt"] as const) {
    if (JSON.stringify(prior[key]) !== JSON.stringify(record[key])) throw new Error("INSTRUCTION_ORIGINAL_IMMUTABLE");
  }
  const previous = prior.continuations ?? [], next = record.continuations ?? [];
  if (previous.some((receipt, i) => JSON.stringify(receipt) !== JSON.stringify(next[i]))) throw new Error("INSTRUCTION_CONTINUATION_APPEND_ONLY");
  if (next.length > previous.length && (prior.launch === true || !["accepted", "queued"].includes(prior.status))) throw new Error("INSTRUCTION_CONTINUATION_UNSAFE");
}
