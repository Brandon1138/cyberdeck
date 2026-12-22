import { expect, it } from "vitest";
import { randomUUID } from "node:crypto";
import { chmod, link, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { SessionRecord } from "../../src/domain/session.js";
import { GrokProviderAdapter } from "../../src/providers/grok/session-adapter.js";
import { grokCommand } from "../../src/providers/grok/host.js";
import { AntigravityProviderAdapter } from "../../src/providers/antigravity/session-adapter.js";
import { antigravityMcpHostPaths } from "../../src/providers/antigravity/mcp-hosting.js";
import { hasReplyPort } from "../../src/providers/relay-reply.js";

const mcp = { nodePath: "/bin/node", cliPath: "/dist/src/cli.js" };
async function workspace(check: (root:string, cwd:string, marker:string)=>Promise<void>) {
  const root = await realpath(await mkdtemp(join(tmpdir(), "relay-port-")));
  const cwd = join(root,randomUUID()), marker=join(cwd,".501-reply-v1");
  try {
    await mkdir(cwd, { mode: 0o700 });
    expect(hasReplyPort(cwd)).toBe(false);
    await writeFile(marker,"", { mode: 0o400 });
    expect(hasReplyPort(cwd)).toBe(true);
    await check(root,cwd,marker);
  } finally { await rm(root,{force:true,recursive:true}); }
}

it("limits 501 reply registration to canonical private directories and single-link empty files", async () => {
  await workspace(async (root,cwd,marker) => {
    const other=join(root,randomUUID());
    await symlink(cwd,other);
    expect(hasReplyPort(other)).toBe(false);
    await chmod(cwd,0o755);
    expect(hasReplyPort(cwd)).toBe(false);
    await chmod(cwd,0o700);
    await chmod(marker,0o644);
    expect(hasReplyPort(cwd)).toBe(false);
    await chmod(marker,0o400);
    await link(marker,join(root,"copy"));
    expect(hasReplyPort(cwd)).toBe(false);
  });
});

it.each(["worker","orchestrator",undefined] as const)("gives a %s only its existing actor and the reply tool", async kind => {
  await workspace(async (root,cwd) => {
    const server={command:mcp.nodePath,args:["/dist/src/providers/relay-reply.js",cwd]};
    const id=randomUUID(), directory=join(root,"launch");
    const options={ mcp, directory, stateDirectory:join(root,"state"), settingsPath:join(root,"settings.json"),
      sourceEnvironment: { PATH:"/usr/bin:/bin", HOME:root } };
    const record = { id, cwd, kind, sandbox:"read-only", approvalMode:"prompt", provider:"grok", model:"fixture-1" } as SessionRecord;
    const grok = new GrokProviderAdapter(options);
    const launch=grok.buildLaunchSpec(record);
    await grok.prepareLaunch(record);
    const config=JSON.parse(await readFile(launch.args[1]!,"utf8"));
    expect(config.reply).toEqual(server);
    expect(config.mcp).toEqual(kind ? {command:mcp.nodePath,args:[mcp.cliPath,"mcp","--actor-session",id]} : null);
    expect(grokCommand(config)).toContain("MCPTool(fleet_reply__reply_to_501)");
    await grok.cleanupLaunch(record);
    const agy = new AntigravityProviderAdapter(options);
    const agyRecord={...record,provider:"antigravity",model:"gemini-fixture-high"};
    const spec = agy.buildLaunchSpec(agyRecord);
    await agy.prepareLaunch(agyRecord);
    const paths=antigravityMcpHostPaths(id,options);
    const { mcpServers }=JSON.parse(await readFile(join(paths.hostDirectory,".agents/mcp_config.json"),"utf8"));
    expect(spec.args).toContain(paths.settingsPath);
    expect(mcpServers).toEqual({ ...(kind?{cyberdeck:config.mcp}:{}), fleet_reply:server });
    const settings=JSON.parse(await readFile(paths.settingsPath,"utf8"));
    expect(settings.permissions.allow).toEqual([...(kind?["mcp(cyberdeck/*)"]:[]),"mcp(fleet_reply/reply_to_501)"]);
    expect(settings.permissions.deny).toEqual(["write_file(*)","command(*)"]);
    expect(spec.args.includes("--remote-control")).toBe(kind==="orchestrator");
    await agy.cleanupLaunch(agyRecord);
    await grok.prepareLaunch({...record,sandbox:"workspace-write"});
    expect(JSON.parse(await readFile(launch.args[1]!,"utf8")).reply).toBeNull();
  });
});
