import { createHash, randomUUID } from "node:crypto";
import { closeSync, constants, fchmodSync, fsyncSync, fstatSync, mkdirSync, openSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { z } from "zod";

const snapshot = z.object({
  day: z.string(), used: z.number().int().nonnegative(), seen: z.array(z.string()).max(100000),
});

// The old snapshot is already a valid first line. Only the first admission of a
// new UTC day replaces it, so even upgrades never rewrite a large seen set.
function startDay(path: string, body: string): void {
  const directory = dirname(path);
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  const temporary = `${path}.${randomUUID()}.next`;
  const handle = openSync(temporary, "wx", 0o600);
  try {
    try { writeFileSync(handle, body); fsyncSync(handle); }
    finally { closeSync(handle); }
    renameSync(temporary, path);
  } catch (error) {
    try { unlinkSync(temporary); } catch { /* preserve original failure */ }
    throw error;
  }
  const parent = openSync(directory, "r");
  try { fsyncSync(parent); } finally { closeSync(parent); }
}

export class TelemetryBudget {
  private day = "";
  private used = 0;
  private readonly seen = new Set<string>();
  private replaceOnAdmission = false;
  private bytes = 0;
  private separator = "";
  private failed = false;
  dropped = 0;
  constructor(private readonly dailyCap: number, private readonly sampleRate = 0.1, private readonly now = () => Date.now(), private readonly stateFile?: string) {
    if (!Number.isSafeInteger(dailyCap) || dailyCap < 0 || dailyCap > 100000 || sampleRate < 0 || sampleRate > 1) throw new Error("TELEMETRY_BUDGET_INVALID");
    if (stateFile !== undefined) {
      let body: string;
      try { body = readFileSync(stateFile, "utf8"); }
      catch (error) {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") return;
        throw error;
      }
      const [first, ...records] = body.split("\n");
      const state = snapshot.parse(JSON.parse(first!));
      this.day = state.day;
      this.used = state.used;
      for (const id of state.seen) this.seen.add(id);
      this.bytes = Buffer.byteLength(body);
      if (!records.length) this.separator = "\n"; // legacy snapshot without newline
      else if (records.pop() !== "") throw new Error("TELEMETRY_BUDGET_TRUNCATED");
      for (const record of records) {
        const id: unknown = JSON.parse(record);
        if (++this.used > 100000 || (id !== null && (typeof id !== "string" || this.seen.has(id)))) {
          throw new Error("TELEMETRY_BUDGET_INVALID");
        }
        if (typeof id === "string") this.seen.add(id);
      }
    }
  }

  private persist(path: string, eventId?: string): void {
    if (this.replaceOnAdmission) {
      const body = JSON.stringify({ day: this.day, used: 1, seen: eventId === undefined ? [] : [eventId] }) + "\n";
      startDay(path, body);
      this.replaceOnAdmission = false;
      this.bytes = Buffer.byteLength(body);
      this.separator = "";
      return;
    }
    const record = this.separator + JSON.stringify(eventId ?? null) + "\n";
    // Never recreate a missing ledger with only the latest admission.
    const handle = openSync(path, constants.O_WRONLY | constants.O_APPEND | constants.O_NOFOLLOW);
    try {
      const file = fstatSync(handle);
      if (file.size !== this.bytes) throw new Error("TELEMETRY_BUDGET_CHANGED");
      if ((file.mode & 0o777) !== 0o600) fchmodSync(handle, 0o600);
      writeFileSync(handle, record);
      fsyncSync(handle);
    } finally { closeSync(handle); }
    this.bytes += Buffer.byteLength(record);
    this.separator = "";
  }

  admit(runId: string, eventId?: string): boolean {
    const day = new Date(this.now()).toISOString().slice(0, 10);
    if (day !== this.day) {
      this.day = day;
      this.used = 0;
      this.seen.clear();
      this.replaceOnAdmission = true;
      this.failed = false;
    }
    if (eventId !== undefined && this.seen.has(eventId)) return false;
    const sample = createHash("sha256").update(runId).digest().readUInt32BE(0) / 2 ** 32;
    if (sample >= this.sampleRate || this.used >= this.dailyCap) { this.dropped += 1; return false; }
    this.used += 1;
    if (eventId !== undefined) this.seen.add(eventId);
    if (this.stateFile !== undefined) {
      // A failed append may have left a partial record. Never export past it.
      if (this.failed) throw new Error("TELEMETRY_BUDGET_WRITE_FAILED");
      try { this.persist(this.stateFile, eventId); }
      catch (error) { this.failed = true; throw error; }
    }
    return true;
  }
  health(): { day: string; used: number; cap: number; dropped: number } { return { day: this.day, used: this.used, cap: this.dailyCap, dropped: this.dropped }; }
}
