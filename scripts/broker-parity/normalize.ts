/**
 * The only rules allowed to erase nondeterminism. One instance per scenario, traversed in
 * request order, sorted response-key order and finally path order. UUID aliases survive
 * across replies, paths, journal keys and embedded IDs. The deterministic bench fixture's
 * 00000000-0000-4000-8xxx-* IDs are data, including unknown targets. Keep pid=0, cursors,
 * revisions, token/content hashes, timeout policy, nulls, error prose and array order.
 *
 * Disk mode substitutes in the original UTF-8 bytes. Never parse/reserialize a journal:
 * field order, duplicate keys, spaces, escapes, CRLF and incomplete tails all matter.
 * SQLite's disposable activity index has a separate logical encoding (see digest.ts).
 */
import { snapshot } from "./proofs.js";

const uuid = /(?<![a-f0-9])[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}(?![a-f0-9])/gi;
const instant = /\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)/g;
const numberField = /("(?:[\w-]+)"\s*:\s*)(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g;

function metric(key: string, value: number): string | undefined {
  if (/^(?:pid|ppid|(?:broker|child|parent|process|host|worker)Pid)$/i.test(key) && value > 0) return "<pid>";
  if (/^(?:timestamp|timeMs|nowMs|.*AtMs)$/.test(key) && value >= 1e9) return "<time>";
  if (/^(?:validateInMs|projectionMs|wallClockMs|oldestAgeSeconds|(?:startup)?stalledForSeconds|(?:elapsed|duration|latency|uptime)(?:Ms|Us|Ns|Seconds)?)$/i.test(key)
    && value >= 0) return "<duration>";
  return undefined;
}

export class Normalizer {
  private readonly aliases = new Map<string, string>();
  constructor(private readonly home: string) {
    if (!home.startsWith("/") || home === "/") throw new Error("Expected an absolute temp HOME");
  }

  text(input: string): string {
    return input.replaceAll("/private" + this.home, "<home>").replaceAll(this.home, "<home>")
      .replace(instant, "<time>")
      .replace(/oldest (?:\d+[+]?|[\d.]+[kM])s\)/g, "oldest <duration>s)")
      .replace(/(Provider startup needs attention after |No observed turn progress for )\d+s/g, "$1<duration>s")
      .replace(uuid, id => {
        if (id.startsWith("00000000-0000-4000-8")) return id;
        if (!this.aliases.has(id)) this.aliases.set(id, "<uuid-" + (this.aliases.size + 1) + ">");
        return this.aliases.get(id)!;
      });
  }

  value(value: unknown, key = ""): unknown {
    if (typeof value === "number") return metric(key, value) ?? value;
    if (typeof value === "string") return this.text(value);
    if (Array.isArray(value)) return value.map(item => this.value(item));
    if (value !== null && typeof value === "object") {
      let row = value as Record<string, unknown>;
      if (typeof row.epoch === "string" && typeof row.snapshotId === "string" && ("coverage" in row || "captured" in row)) {
        row = { ...row, snapshotId: snapshot(row) };
      }
      if (key === "wait" && typeof row.waitId === "string") {
        row = { ...row };
        for (const k of ["remainingSeconds", "segmentSeconds"]) {
          if (typeof row[k] === "number" && row[k] >= 0) row[k] = "<duration>";
        }
      }
      return Object.fromEntries(Object.keys(row).sort().map(k => [this.text(k), this.value(row[k], k)]));
    }
    return value;
  }

  disk(text: string): string {
    return this.text(text).replace(numberField, (raw, prefix: string, value: string) => {
      const replacement = metric(prefix.split('"')[1]!, Number(value));
      return replacement === undefined ? raw : prefix + JSON.stringify(replacement);
    });
  }
}
