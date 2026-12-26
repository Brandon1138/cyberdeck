import { readFileSync } from "node:fs";

export const frames = JSON.parse(readFileSync(new URL("./compact-trust.json", import.meta.url), "utf8")) as
  Record<"claude" | "codex", [string, string]>;
