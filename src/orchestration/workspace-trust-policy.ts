import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { lstat, realpath } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import type { BrokerEvent } from "../domain/events.js";
import type { ModalAnswerPolicy } from "./modal-answer-policy.js";

const run = promisify(execFile);
const localSettings = [
  ".claude/settings.json", ".claude/settings.local.json", ".claude/hooks", ".claude/hooks.json",
  ".mcp.json", ".codex/config.toml", ".codex/hooks.json", ".codex/hooks", ".codex/rules",
];
async function entry(path: string) {
  return lstat(path).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return undefined;
    throw error;
  });
}

async function privateCheckout(path: string): Promise<boolean> {
  if (!path.startsWith("/") || path.split("/").length < 3 || path.trim() !== path || /\p{Cc}/u.test(path)
    || ["/private/tmp", "/private/var", "/var/tmp", "/Users/Shared"].includes(path)
    || homedir() === path || homedir().startsWith(path + "/") || await realpath(path) !== path) return false;
  const meta = await lstat(path);
  if (!meta.isDirectory() || meta.uid !== process.getuid?.() || (meta.mode & 0o022) !== 0) return false;
  for (const dir of [".claude", ".codex"]) {
    const info = await entry(join(path, dir));
    if (info && (!info.isDirectory() || info.uid !== meta.uid || (info.mode & 0o022) !== 0)) return false;
  }
  for (const file of localSettings) if (await entry(join(path, file))) return false;
  return true;
}

/** Only an exact checkout registered by the primary can inherit its grant.
 * The provider's displayed directory is never used as a filesystem probe. */
export async function exactTrustRoot(cwd: string): Promise<string | undefined> {
  const git = async (dir: string, ...args: string[]) => (await run("git", [
    "--no-optional-locks", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
    "-c", "protocol.allow=never", ...args,
  ], { cwd: dir, timeout: 5000, env: { PATH: "/usr/bin:/bin:/opt/homebrew/bin", GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: "/dev/null", GIT_TERMINAL_PROMPT: "0", LC_ALL: "C" } })).stdout.trim();
  try {
    if (!await privateCheckout(cwd) || await git(cwd, "rev-parse", "--show-toplevel") !== cwd) return undefined;
    const list = await git(cwd, "worktree", "list", "--porcelain", "-z");
    const roots = list.split("\0").filter(s => s.startsWith("worktree ")).map(s => s.slice(9));
    const primary = roots[0];
    if (!primary || !roots.includes(cwd) || primary !== cwd && !await privateCheckout(primary)) return undefined;
    const common = (dir: string) => git(dir, "rev-parse", "--path-format=absolute", "--git-common-dir");
    return await common(cwd) === await common(primary) ? primary : undefined;
  } catch {
    return undefined;
  }
}

/** The provider invokes authorize under its writer lock, before an actual
 * mutation. A repeat launch with a saved decision leaves no second receipt. */
export function grantGatedTrust(provider: "claude" | "codex", settings: string,
  writer: { trust(cwd: string, authorize: (path: string) => Promise<boolean>): Promise<string> },
  policy: Pick<ModalAnswerPolicy, "allowsWorkspaceTrust">, journal: { append(event: BrokerEvent): Promise<void> }) {
  return async (cwd: string): Promise<void> => {
    const safeFile = async () => {
      const meta = await entry(settings);
      return !meta || (meta.isFile() && meta.nlink === 1 && meta.uid === process.getuid?.());
    };
    if (!await policy.allowsWorkspaceTrust(cwd) || !await safeFile()) return;
    const requestId = randomUUID();
    const event = (type: "workspace.trust.requested" | "workspace.trust.result", status: string) =>
      journal.append({ id: randomUUID(), type, occurredAt: new Date().toISOString(),
        data: { requestId, cwd, provider, method: "provision", status } });
    let requested = false;
    let approved = false;
    try {
      await writer.trust(cwd, async canonical => {
        if (canonical !== cwd || requested) return false;
        await event("workspace.trust.requested", "requested");
        requested = true;
        approved = await policy.allowsWorkspaceTrust(cwd) && await safeFile();
        return approved;
      });
    } catch (error) {
      if (requested) await event("workspace.trust.result", "uncertain");
      throw error;
    }
    if (requested) await event("workspace.trust.result", approved ? "written" : "refused");
  };
}
