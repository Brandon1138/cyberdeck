import { execFileSync } from "node:child_process";
import { chmod, link, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { BrokerEvent } from "../../src/domain/events.js";
import { GitWorkspaceProbe } from "../../src/orchestration/git-workspace-probe.js";
import { ModalAnswerPolicy } from "../../src/orchestration/modal-answer-policy.js";
import { exactTrustRoot, grantGatedTrust } from "../../src/orchestration/workspace-trust-policy.js";
import { ModalAnswerGrantStore } from "../../src/persistence/modal-answer-grant-store.js";
import { Journal } from "../../src/persistence/journal.js";
import { ClaudeWorkspaceTrust } from "../../src/providers/claude/workspace-trust.js";
import { CodexWorkspaceTrust } from "../../src/providers/codex/workspace-trust.js";

const fixtures: string[] = [];
afterEach(async () => { for (const dir of fixtures.splice(0)) await rm(dir, { recursive: true, force: true }); });

async function setup() {
  const state = await realpath(await mkdtemp(join(tmpdir(), "trust-")));
  fixtures.push(state);
  const repo = join(state, "private repo");
  await mkdir(repo, { mode: 0o700 });
  const git = (...args: string[]) => execFileSync("git", ["-c", "core.hooksPath=/dev/null", "-c", "protocol.allow=never", ...args],
    { cwd: repo, env: { PATH: "/usr/bin:/bin:/opt/homebrew/bin", HOME: state, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" } });
  git("init", "-q");
  const grants = new ModalAnswerGrantStore(state);
  const policy = new ModalAnswerPolicy({ grants, probe: new GitWorkspaceProbe() });
  return { state, repo, git, grants, policy };
}

describe("host startup trust", () => {
  it("admits a registered private worktree but refuses aliases, children, shared roots, settings and hooks", async () => {
    const { state, repo, git, policy, grants } = await setup();
    git("-c", "user.name=fixture", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture", "--allow-empty");
    const linked = join(state, "linked");
    git("worktree", "add", "-q", "--detach", linked);
    await chmod(linked, 0o700);
    await grants.set(repo, true);
    expect(await policy.allowsWorkspaceTrust(linked)).toBe(true);
    const child = join(linked, "child");
    await mkdir(child);
    const alias = join(state, "alias");
    await symlink(linked, alias);
    for (const path of [child, alias, linked + "/.", "/", "/private/tmp"]) expect(await exactTrustRoot(path)).toBeUndefined();
    await chmod(linked, 0o777);
    expect(await policy.allowsWorkspaceTrust(linked)).toBe(false);
    await chmod(linked, 0o700);
    for (const file of [".claude/settings.json", ".codex/hooks.json", ".mcp.json"]) {
      const path = join(linked, file);
      await mkdir(join(path, ".."), { recursive: true });
      await writeFile(path, "{}");
      expect(await policy.allowsWorkspaceTrust(linked)).toBe(false);
      await rm(path);
    }
    await grants.set(repo, false);
    expect(await policy.allowsWorkspaceTrust(linked)).toBe(false);
  });

  it.each(["claude", "codex"] as const)("checks and journals a single %s change inside the serialized writer", async provider => {
    const { state, repo, policy, grants } = await setup();
    const settings = join(state, provider + ".fixture");
    const writer = provider === "claude" ? new ClaudeWorkspaceTrust({ settingsPath: settings }) : new CodexWorkspaceTrust({ configPath: settings });
    const journal = new Journal(state);
    const provision = grantGatedTrust(provider, settings, writer, policy, journal);
    await provision(repo);
    await expect(readFile(settings)).rejects.toMatchObject({ code: "ENOENT" });
    await grants.set(repo, true);
    const shared = join(state, "shared");
    await writeFile(shared, "{}");
    for (const create of [link, symlink]) {
      await create(shared, settings);
      await provision(repo);
      expect(await readFile(shared, "utf8")).toBe("{}");
      await rm(settings);
    }
    const failed = grantGatedTrust(provider, settings, writer, policy, { append: async () => { throw new Error("audit unavailable"); } });
    await expect(failed(repo)).rejects.toThrow("audit unavailable");
    await expect(readFile(settings)).rejects.toMatchObject({ code: "ENOENT" });
    const revoke = grantGatedTrust(provider, settings, writer, policy, { append: async (event: BrokerEvent) => {
      await journal.append(event);
      if (event.type === "workspace.trust.requested") await grants.set(repo, false);
    } });
    await revoke(repo);
    await expect(readFile(settings)).rejects.toMatchObject({ code: "ENOENT" });
    await grants.set(repo, true);
    await Promise.all([provision(repo), provision(repo)]);
    const body = await readFile(settings, "utf8");
    if (provider === "claude") expect(JSON.parse(body)).toEqual({ projects: { [repo]: { hasTrustDialogAccepted: true } } });
    else expect(body.trim()).toBe('[projects."' + repo + '"]\ntrust_level = "trusted"');
    const rows = (await readFile(journal.path, "utf8")).trim().split("\n").map(line => JSON.parse(line) as BrokerEvent);
    expect(rows.map(event => event.data.status)).toEqual(["requested", "refused", "requested", "written"]);
    expect(rows[2]?.data.requestId).toBe(rows[3]?.data.requestId);
  });
});
