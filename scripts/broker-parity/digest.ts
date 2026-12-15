import { isUtf8 } from "node:buffer";
import { createHash } from "node:crypto";
import { readFile, readdir, lstat } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { verifyIndex, WriteProofs } from "./proofs.js";
import type { Normalizer } from "./normalize.js";

const sha256 = (data: string | Buffer) => createHash("sha256").update(data).digest("hex");

// A rebuilt index contains epoch milliseconds and the hash of each *unnormalized* frame.
// Validate both against the actual segment before excluding them from this logical digest.
// The segment digest itself covers the normalized frame, including field order.
async function activityIndex(path: string, root: string, writes: boolean): Promise<string> {
  const db = new DatabaseSync(path, { readOnly: true });
  const hash = createHash("sha256");
  try {
    let segment = -1;
    let bytes: Buffer = Buffer.alloc(0);
    for (const row of db.prepare("SELECT * FROM activity ORDER BY sequence").iterate()) {
      if (row.segment !== segment) {
        segment = Number(row.segment);
        bytes = await readFile(join(root, "activity", segment ? "activity-segment-" + segment + ".jsonl" : "activity.jsonl"));
      }
      const { observed, frameHash, ...fields } = row;
      const frame = bytes.subarray(Number(row.offset), Number(row.offset) + Number(row.bytes));
      if (sha256(frame) !== Buffer.from(frameHash as Uint8Array).toString("hex")
        || Date.parse(JSON.parse(frame.toString("utf8")).observedAt) !== observed) {
        throw new Error("Activity index mismatch at sequence " + row.sequence);
      }
      if (writes) {
        verifyIndex(JSON.parse(frame.toString("utf8")), fields.source, fields.proof);
        delete fields.source;
        delete fields.proof;
      }
      hash.update(JSON.stringify(fields) + "\n");
    }
    for (const row of db.prepare("SELECT * FROM retired ORDER BY source").iterate()) {
      hash.update(JSON.stringify(row) + "\n");
    }
    return hash.digest("hex");
  } finally { db.close(); }
}

export async function digest(root: string, normalize: Normalizer, writes = false) {
  const proofs = writes ? new WriteProofs() : undefined;
  const modes: Record<string, number> = Object.create(null);
  const files: Record<string, string> = Object.create(null);
  const directories: string[] = [];
  const rootInfo = await lstat(root);
  if (!rootInfo.isDirectory()) throw new Error("State root is no longer a directory");
  if (writes) modes["."] = rootInfo.mode & 0o777;
  async function visit(dir: string) {
    for (const entry of (await readdir(join(root, dir))).sort()) {
      const name = join(dir, entry);
      const path = join(root, name);
      const info = await lstat(path);
      const label = normalize.text(name);
      if (writes) modes[label] = info.mode & 0o777;
      if (info.isDirectory()) {
        directories.push(label);
        await visit(name);
        continue;
      }
      if (!info.isFile() || Object.hasOwn(files, label)) throw new Error("Unexpected state entry " + name);
      if (name === "activity/activity-index.sqlite") {
        files[label] = await activityIndex(path, root, writes);
      } else {
        const bytes = await readFile(path);
        const binary = name.endsWith(".sqlite") || name.endsWith(".bin") || !isUtf8(bytes);
        if (binary) files[label] = sha256(bytes);
        else {
          const text = bytes.toString("utf8");
          files[label] = sha256(normalize.disk(proofs?.disk(name, text) ?? text));
        }
      }
    }
  }
  await visit("");
  proofs?.check();
  return { ...writes ? { modes } : {}, directories: directories.sort(), files: Object.fromEntries(Object.entries(files).sort(([a],[b]) => a < b ? -1 : 1)) };
}
