import { describe, expect, it } from "vitest";
import { PassThrough } from "node:stream";
import { mkdtemp, readFile, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { SessionRecord } from "../../src/domain/session.js";
import { providerTerminalActivity } from "../../src/domain/terminal-replay.js";
import { describeBlockedModal, modalAnswerKeySequence } from "../../src/domain/modal-descriptor.js";
import { frameInputReady, frameComposerState } from "../../src/runtime/composer-state.js";
import { GrokProviderAdapter } from "../../src/providers/grok/session-adapter.js";
import { boundId, publishBinding, type GrokConfig } from "../../src/providers/grok/binding.js";
import { GrokClient } from "../../src/providers/grok/acp.js";
import { display, grokCommand } from "../../src/providers/grok/host.js";
import { isGrokListing, parseGrokModelListing } from "../../src/orchestration/worker-capability-catalog.js";
import { validateWorkerSelection } from "../../src/orchestration/worker-capabilities.js";

const config: GrokConfig = { id: "worker", kind: "worker", model: "sample-2", cwd: "/tmp/example", binding: "/tmp/unused",
  sandbox: "workspace-write", instructions: "please follow the broker", mcp: { command: "/bin/node",
    args: ["/app/src/cli.js", "mcp", "--actor-session", "worker"] } };
const sample = { ...config, provider: "grok", approvalMode: "prompt" } as unknown as SessionRecord;
const init = { protocolVersion: 1, agentCapabilities: { sessionCapabilities: { resume: {} } } };

function peer(allow = false) {
  const from = new PassThrough();
  const to = new PassThrough();
  const sent: Record<string, unknown>[] = [];
  const titles: string[] = [];
  const failures: Error[] = [];
  to.on("data", chunk => sent.push(JSON.parse(chunk.toString("utf8"))));
  const client = new GrokClient(from, to, { permission: async title => { titles.push(title); return allow; },
    activity: () => {}, disconnected: err => failures.push(err) });
  const reply = (data: object) => {
    const bytes = Buffer.from(JSON.stringify({ jsonrpc: "2.0", ...data }) + "\n");
    for (let i=0; i<bytes.length; i+=7) from.write(bytes.subarray(i,i+7));
  };
  return { client, sent, titles, failures, reply, from };
}

async function opened(allow = false) {
  const p = peer(allow);
  const connect = p.client.connect(config);
  p.reply({ id: 1, result: init });
  await Promise.resolve();
  expect(p.sent[1]).toMatchObject({ method: "session/new", params: { cwd: config.cwd,
    mcpServers: [{ name: "cyberdeck", ...config.mcp, env: [] }] } });
  p.reply({ id: 2, result: { sessionId: "native-id", models: { currentModelId: config.model } } });
  expect(await connect).toBe("native-id");
  return p;
}

describe("Grok Build dedicated host", () => {
  it("keeps pinned Cursor, unreadable listings, aliases, prose and flags out of Grok discovery", () => {
    const listing = "Notice\nDefault model: sample-2\nAvailable models:\n  - default\n  * sample-2 (default)\n" +
      "  - sample-2\n  - model_B:1.0\n  - --force\n  - prose sentence\n  - foo;bar\nTip:\n  - misleading";
    expect(isGrokListing(listing)).toBe(true);
    expect(isGrokListing("Available models:\nfoo - Foo\n")).toBe(false);
    expect(parseGrokModelListing(listing)).toEqual([{ id: "sample-2" }, { id: "model_B:1.0" }]);
    expect(parseGrokModelListing("  - foo\n")).toEqual([]);
    expect(validateWorkerSelection({ provider: "grok", model: "sample-2" })).toMatchObject({ ok: false });
    expect(validateWorkerSelection({ provider: "grok" })).toMatchObject({ ok: false });
  });

  it("binds actor, rules, cwd and sandbox without shared MCP configuration or cross-provider keys", async () => {
    const root = await mkdtemp(join(tmpdir(), "grok-launch-"));
    try {
      const adapter = new GrokProviderAdapter({ mcp: { nodePath: "/bin/node", cliPath: "/app/src/cli.js" },
        stateDirectory: root, directory: join(root, "launch"), sourceEnvironment: { XAI_API_KEY: "hidden", HOME: root } });
      const spec = adapter.buildLaunchSpec(sample, "initial");
      expect(spec.args).toEqual(["/app/src/providers/grok/host.js", join(root,"launch/worker/grok.json"), "new", "initial"]);
      expect(spec.sensitiveArgIndexes).toEqual([3]);
      expect(spec.env["XAI_API_KEY"]).toBeUndefined();
      await adapter.prepareLaunch({ ...sample, providerInstructions: "test rules" });
      const local = JSON.parse(await readFile(spec.args[1]!, "utf8")) as GrokConfig;
      expect(local.mcp).toEqual(config.mcp);
      expect(grokCommand(local)).toEqual(["--sandbox", "workspace", "--permission-mode", "default",
        "--no-memory", "--no-subagents", "agent", "--no-leader", "--model", "sample-2", "stdio"]);
      expect(grokCommand({ ...local, sandbox: "read-only" })[1]).toBe("read-only");
      for (const model of [null, "default", "--force", "_bad", "constructor"]) {
        expect(() => grokCommand({ ...local, model })).toThrow("Invalid Grok model");
      }
      expect(() => adapter.buildResumeSpec(sample)).toThrow();
      await publishBinding(local, "native-id");
      await expect(publishBinding(local, "another")).rejects.toMatchObject({ code: "EEXIST" });
      expect((await stat(local.binding)).mode & 0o777).toBe(0o600);
      await adapter.cleanupLaunch(sample);
      expect(adapter.buildResumeSpec(sample).args[2]).toBe("resume");
      expect(() => adapter.buildResumeSpec({ ...sample, cwd: "/other" })).toThrow();
      expect(() => boundId(local, { ...local, nativeSessionId: "../other" })).toThrow();
      expect(() => boundId(local, { ...local, effort: "medium", nativeSessionId: "native-id" })).toThrow("effort");
      expect(() => adapter.buildLaunchSpec({ ...sample, model: undefined } as unknown as SessionRecord)).toThrow();
      expect(() => adapter.buildLaunchSpec({ ...sample, model: "--force" })).toThrow();
      expect(() => adapter.buildLaunchSpec({ ...sample, effort: "high" })).not.toThrow();
      expect(() => adapter.buildLaunchSpec({ ...sample, model: undefined, effort: "high" } as unknown as SessionRecord)).toThrow();
      expect(() => adapter.buildLaunchSpec({ ...sample, approvalMode: "auto" })).toThrow();
      expect(adapter.submitInput("one\nà\r1").toString()).toBe("CD1 " + Buffer.from("one\nà\r1").toString("base64") + "\r");
    } finally { await rm(root, { force: true, recursive: true }); }
  });

  it("requires the same conversation for resume and rejects a different provider result", async () => {
    const p = peer();
    const connect = p.client.connect(config, "native-id");
    p.reply({ id: 1, result: init });
    await Promise.resolve();
    expect(p.sent[1]).toMatchObject({ method: "session/resume", params: { sessionId: "native-id" } });
    p.reply({ id: 2, result: { sessionId: "wrong" } });
    await expect(connect).rejects.toThrow("different session");
    expect(p.sent).toHaveLength(2);
  });

  it.each(["sessionId","cwd","model"])("rejects a mismatched or unconfirmed %s in resume metadata", async field => {
    const p = peer();
    const connect = p.client.connect(config, "native-id");
    p.reply({ id: 1, result: init });
    await Promise.resolve();
    const detail = { sessionId: field === "sessionId" ? "another" : "native-id",
      cwd: field === "cwd" ? "/elsewhere" : config.cwd,
      ...(field === "model" ? {} : {currentModelId:config.model}) };
    p.reply({ id: 2, result: { _meta: { "x.ai/sessionDetail": detail } } });
    await expect(connect).rejects.toThrow(/different session|different workspace|requested model/);
    expect(p.sent).toHaveLength(2);
  });

  it.each(["new","resume","unsupported","refused","drift"])("requires an ACP Ask session before read-only work (%s)", async mode => {
    const p = peer();
    const sessionId = "bound";
    const connect = p.client.connect({ ...config, sandbox: "read-only" }, mode === "resume" ? sessionId : undefined);
    p.reply({ id: 1, result: init });
    await Promise.resolve();
    p.reply({ id: 2, result: { sessionId, models: { currentModelId: config.model },
      modes: { currentModeId: "default", availableModes: mode === "unsupported" ? [] : [{ id: "ask" }] } } });
    if (mode === "unsupported") {
      await expect(connect).rejects.toThrow("Ask mode");
      expect(p.sent).toHaveLength(2);
      return;
    }
    await Promise.resolve();
    expect(p.sent[2]).toMatchObject({ method: "session/set_mode", params: { sessionId, modeId: "ask" } });
    if (mode === "refused") {
      p.reply({ id: 3, error: { code: -1, message: "no" } });
      await expect(connect).rejects.toThrow();
      expect(p.sent).toHaveLength(3);
      return;
    }
    p.reply({ id: 3, result: {} });
    await expect(connect).resolves.toBe(sessionId);
    if (mode === "drift") {
      p.reply({ method: "session/update", params: {sessionId, update: { sessionUpdate: "current_mode_update", currentModeId: "default" }}});
      expect(p.failures[0]?.message).toContain("left read-only");
      await expect(p.client.prompt("never")).rejects.toThrow();
      expect(p.sent).toHaveLength(3);
    }
  });

  it.each(["new","resume","already","refused","missing","wrong-model","wrong-effort","duplicate"])
  ("checks effective reasoning effort before any prompt (%s)", async mode => {
    const p = peer();
    const sessionId = "bound";
    const connected = p.client.connect({ ...config, effort: "medium" }, mode === "new" ? undefined : sessionId);
    p.reply({ id: 1, result: init });
    await Promise.resolve();
    const options = (currentValue: string, model = config.model) => {
      const selector = { id:"reasoning_effort", type:"select", currentValue,
        options: mode === "missing" ? [{value:"high"}] : [{value:"high"},{value:"medium"}] };
      return [{ id:"model", currentValue:model },selector,...(mode==="duplicate" ? [selector] : [])];
    };
    p.reply({id:2,result:{sessionId,configOptions:options(mode==="already" ? "medium" : "high")}});
    await Promise.resolve();
    await expect(p.client.prompt("premature")).rejects.toThrow("not ready");
    if (!["already","missing","duplicate"].includes(mode)) {
      expect(p.sent[2]).toMatchObject({method:"session/set_config_option",
        params:{sessionId,configId:"reasoning_effort",value:"medium"}});
      if (mode === "refused") p.reply({id:3,error:{code:-1,message:"unavailable"}});
      else p.reply({id:3,result:{configOptions:options(mode==="wrong-effort"?"high":"medium",
        mode==="wrong-model"?"changed":config.model)}});
    }
    if (["new","resume","already"].includes(mode)) await expect(connected).resolves.toBe(sessionId);
    else {
      await expect(connected).rejects.toThrow();
      await expect(p.client.prompt("blocked")).rejects.toThrow("not ready");
    }
    expect(p.sent.some(msg=>msg["method"]==="session/prompt")).toBe(false);
  });

  it("checks a mismatching model, fails closed if the provider refuses the requested change", async () => {
    const p = peer();
    const connect = p.client.connect(config);
    p.reply({ id: 1, result: init });
    await Promise.resolve();
    const option = { id: "model", category: "model", currentValue: "other" };
    p.reply({ id: 2, result: { sessionId: "native-id", configOptions: [option] } });
    await Promise.resolve();
    expect(p.sent[2]).toMatchObject({ method: "session/set_config_option", params: {value: config.model} });
    p.reply({ id: 3, result: { configOptions: [option] } });
    await expect(connect).rejects.toThrow("requested model");
  });

  it("assembles only this session’s assistant chunks and ignores thought, tool and stale traffic", async () => {
    const p = await opened();
    const result = p.client.prompt("a\nb");
    expect(p.sent[2]).toMatchObject({method:"session/prompt",params:{sessionId:"native-id",prompt:[{type:"text",text:"a\nb"}]}});
    const add = (text: string, sessionId="native-id", sessionUpdate="agent_message_chunk") =>
      p.reply({method:"session/update", params:{sessionId,update:{sessionUpdate,content:{type:"text",text}}}});
    add("ignored", "other");
    add("private", "native-id", "agent_thought_chunk");
    add("hi 👋");
    add(" there");
    p.reply({ id: 3, result: {stopReason: "end_turn"} });
    await expect(result).resolves.toBe("hi 👋 there");
    add("stale");
    const next = p.client.prompt("continue");
    await expect(p.client.prompt("overlap")).rejects.toThrow("not ready");
    p.reply({ id: 4, result: {stopReason:"cancelled"} });
    await expect(next).rejects.toThrow("did not complete");
  });

  it.each([true, false])("permission is one-time, uses a scoped choice and never grants permanent access (%s)", async yes => {
    const p = await opened(yes);
    const result = p.client.prompt("inspect");
    const request = { sessionId: "native-id", toolCall: { title: "Read README" }, options:
      ["allow_always","reject_always","allow_once","reject_once"].map(kind=>({kind,optionId:kind+"-id"})) };
    p.reply({ id: 40, method:"session/request_permission", params:{...request,sessionId:"wrong"} });
    p.reply({ id: 41, method:"session/request_permission", params:request });
    p.reply({ id: 42, method:"fs/write_text_file", params:{} });
    await new Promise(resolve=>setImmediate(resolve));
    expect(p.titles).toEqual(["Read README"]);
    expect(p.sent).toEqual(expect.arrayContaining([
      {jsonrpc:"2.0",id:40,result:{outcome:{outcome:"cancelled"}}},
      {jsonrpc:"2.0",id:41,result:{outcome:{outcome:"selected",optionId:yes?"allow_once-id":"reject_once-id"}}},
      expect.objectContaining({id:42,error:expect.objectContaining({code:-32601})}),
    ]));
    p.reply({ id:3, result:{stopReason:"end_turn"} });
    await result;
  });

  it("rejects ambiguous one-time permissions even when an always option reuses the same ID", async () => {
    const p=await opened(true);
    const work=p.client.prompt("read");
    const options=[{kind:"allow_once",optionId:"shared"},{kind:"allow_always",optionId:"shared"}];
    p.reply({id:56,method:"session/request_permission",params:{sessionId:"native-id",toolCall:{title:"Read"},options}});
    await new Promise(resolve=>setImmediate(resolve));
    expect(p.titles).toEqual([]);
    expect(p.sent.at(-1)).toMatchObject({id:56,result:{outcome:{outcome:"cancelled"}}});
    p.reply({id:3,result:{stopReason:"end_turn"}});
    await work;
  });

  it("fails closed on login, malformed frames, and transport loss during a turn", async () => {
    const p = peer();
    const connected = p.client.connect(config);
    p.reply({id:1,result:init});
    await Promise.resolve();
    p.reply({id:2,error:{code:-32000,message:"Authentication required"}});
    await expect(connected).rejects.toThrow("login");
    for (const invalid of [true,false]) {
      const q = await opened();
      const result = q.client.prompt("read");
      if (invalid) q.from.write("invalid\n");
      else q.from.end();
      await expect(result).rejects.toThrow(invalid ? "Malformed" : "disconnected");
      expect(q.failures).toHaveLength(1);
    }
  });

  it("reads only the active composer and never accepts a quoted marker as a completed turn", () => {
    const prompt = "Grok Build approval 3178ca79-66ab-47e1-a6fa-2138cf2c7546\n  Read README\n1. Allow once    2. Deny\nGrok Build permission\n";
    expect(providerTerminalActivity("grok", prompt)).toBe("needs-input");
    const modal = describeBlockedModal("grok", prompt);
    expect(modal.kind).toBe("permission-approval");
    expect(modal.answers.map(a=>a.id)).toEqual(["approve","deny"]);
    expect(modalAnswerKeySequence("grok", modal.kind, "approve")).toEqual(Buffer.from("1\r"));
    expect(modalAnswerKeySequence("grok", modal.kind, "deny")).toEqual(Buffer.from("2\r"));
    const working = prompt + "\nGrok Build working\n";
    expect(providerTerminalActivity("grok",working)).toBe("working");
    expect(frameInputReady("grok",working)).toBe(false);
    const ready = working + "\n" + display("Grok Build permission\nfoo\x1b[2J") + "\nGrok> ";
    expect(providerTerminalActivity("grok",ready)).toBe("awaiting-input");
    expect(frameInputReady("grok",ready)).toBe(true);
    expect(frameInputReady("grok",ready+"draft")).toBe(false);
    expect(frameComposerState("grok",ready+"draft",{modalOpen:false})).toMatchObject({occupied:true,content:"draft"});
    expect(display("\x1b[2J\nGrok>")).not.toContain("\x1b");
    expect(providerTerminalActivity("grok",display("Grok>"))).toBe("unknown");
  });
});
