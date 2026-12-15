import { createHash } from "node:crypto";

const hash = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");

export function utcMillis(value: unknown): value is string {
  return typeof value === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(value)
    && Number.isFinite(Date.parse(value)) && new Date(value).toISOString() === value;
}

// randomUUID() and Date.toISOString() in WorkflowService.create. Validate the
// original fields, never serialize a parsed object back into the byte digest.
export function validateRun(value: unknown) {
  const { id, createdAt, updatedAt } = (value ?? {}) as Record<string, unknown>;
  if (typeof id !== "string" || !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id)
    || !utcMillis(createdAt) || !utcMillis(updatedAt)) throw new Error("Invalid workflow ID or timestamp");
}

// The isolated wait covers terminal workers with no active intervention,
// blocked continuation or report backlog. Any different signal needs a new fixture.
export function snapshot(row: Record<string, unknown>) {
  const { epoch, gaps, snapshotId } = row;
  const captured = (row.coverage as { captured?: unknown } | undefined)?.captured ?? row.captured;
  if (!Array.isArray(captured) || typeof epoch !== "string" || !Array.isArray(gaps)) {
    throw new Error("Missing attention snapshot inputs");
  }
  const signals = captured.map(({ sessionId }) => ({ sessionId, intervention: false, blocked: false, backlog: false }));
  if (hash({ epoch, captured, gaps, signals }) !== snapshotId) throw new Error("Invalid attention snapshot");
  return "<verified-snapshot>";
}

// Replace only the named field in the original text. The committed payload
// (including its original order, whitespace and escapes) is independently hashed.
function replace(line: string, key: string, digest: string, alias: string) {
  const pattern = new RegExp('("' + key + '"\\s*:\\s*")' + digest + '"');
  if (!pattern.test(line)) throw new Error("Missing digest field " + key);
  return line.replace(pattern, '$1' + alias + '"');
}

function completeRows(text: string, convert: (line: string) => string) {
  return text.replace(/[^\n]+(?=\n)/g, convert);
}

export class WriteProofs {
  private readonly instructions = new Set<string>();
  private readonly activityKeys = new Set<string>();
  private readonly reports = new Map<string, string>();
  private readonly projections = new Map<string, string>();
  private head = hash([]);
  private count = 0;
  private sawHead = false;

  check() {
    if (this.count && !this.sawHead) throw new Error("Missing Strigoi head");
    // Activity sorts before orchestration in the tree. Resolve the raw links
    // after reading both journals, before accepting any normalized digest.
    for (const key of this.activityKeys) {
      if (!this.instructions.has(key)) throw new Error("Missing instruction for activity source " + key);
    }
    for (const [id, digest] of this.projections) {
      if (digest !== this.reports.get(id)) throw new Error("Mismatched worker activity source " + id);
    }
  }

  disk(name: string, text: string): string {
    if (name === "orchestration/workflow-runs.jsonl") return completeRows(text, line => {
      if (line.trim()) validateRun(JSON.parse(line));
      return line;
    });
    if (name === "orchestration/instructions.jsonl") return completeRows(text, line => {
      const { id, status, updatedAt } = JSON.parse(line);
      this.instructions.add(`instruction:${id}:${status}:${updatedAt}`);
      return line;
    });
    if (name.startsWith("orchestration/attention-v1/") && name.endsWith(".json")) {
      const row = JSON.parse(text);
      return replace(text, "snapshotId", row.snapshotId, snapshot(row));
    }
    if (name === "orchestration/strigoi/records.jsonl") return completeRows(text, line => {
      const { revision, requestHash, state } = JSON.parse(line);
      if (hash({ expected: revision - 1, next: state }) !== requestHash) throw new Error("Invalid Strigoi request hash");
      return replace(line, "requestHash", requestHash, "<verified-request>");
    });
    if (name === "orchestration/strigoi/sources.jsonl") return completeRows(text, line => {
      const { previous, sources, sha256 } = JSON.parse(line);
      if (previous !== this.head || hash({ previous, sources }) !== sha256) throw new Error("Invalid Strigoi chain");
      const prior = this.count ? replace(line, "previous", previous, "<link-" + this.count + ">") : line;
      this.head = sha256;
      return replace(prior, "sha256", sha256, "<link-" + ++this.count + ">");
    });
    if (name === "orchestration/strigoi/sources.jsonl.head") {
      const { count, sha256 } = JSON.parse(text);
      if (this.head !== sha256 || count !== this.count) throw new Error("Invalid Strigoi head");
      this.sawHead = true;
      return replace(text, "sha256", sha256, "<link-" + count + ">");
    }
    // Closed benchmark reports have synthetic historical commitments and
    // remain byte-compared. Only this campaign's unmerged event has a live timestamp.
    if (name === "orchestration/worker-coordination-v1.jsonl") return completeRows(text, line => {
      for (const event of JSON.parse(line).events ?? []) {
        if (event.eventId !== "parity-progress") continue;
        const { ordinal, receivedAt, submissionHash, state, ...input } = event;
        if (hash(input) !== submissionHash) throw new Error("Invalid worker event hash");
        this.reports.set(event.eventId, submissionHash);
        line = replace(line, "submissionHash", submissionHash, "<verified-report>");
      }
      return line;
    });
    if (/^activity\/activity(?:-segment-\d+)?\.jsonl$/.test(name)) return completeRows(text, line => {
      const { coordination, sourceHash, sourceKey, instructionId, kind, occurredAt } = JSON.parse(line);
      if (sourceKey?.startsWith("instruction:") || kind?.startsWith("instruction.")) {
        const status = kind === "instruction.settled" ? "completed" : kind?.slice("instruction.".length);
        if (!kind?.startsWith("instruction.") || !instructionId || !utcMillis(occurredAt)
          || sourceKey !== `instruction:${instructionId}:${status}:${occurredAt}`) {
          throw new Error("Invalid instruction activity source " + sourceKey);
        }
        this.activityKeys.add(sourceKey);
      }
      if (coordination?.reportId !== "parity-progress" || coordination.state !== "received") return line;
      if (!/^[a-f0-9]{64}$/.test(sourceHash) || this.projections.has(coordination.reportId)) {
        throw new Error("Invalid worker report projection");
      }
      this.projections.set(coordination.reportId, sourceHash);
      return replace(line, "sourceHash", sourceHash, "<verified-report>");
    });
    return text;
  }
}

// Phase 2 source keys can contain generated audit IDs or instruction times.
// Verify the raw SQLite commitments before normalizing the logical index.
// The independently compared activity journal retains the entire normalized input.
export function verifyIndex(event: Record<string, unknown>, source: unknown, proof: unknown) {
  const { sequence, observedAt, ...fields } = event;
  const key = event.sourceKey;
  if (typeof key !== "string" || !(source instanceof Uint8Array)
    || createHash("sha256").update(key).digest("hex") !== Buffer.from(source).toString("hex")) {
    throw new Error("Activity source mismatch at sequence " + sequence);
  }
  const expected = key.startsWith("coordination:") ? hash([2, fields]) : null;
  if (proof instanceof Uint8Array ? Buffer.from(proof).toString("hex") !== expected : proof !== null || expected !== null) {
    throw new Error("Activity proof mismatch at sequence " + sequence);
  }
}
