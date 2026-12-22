import { expect, it } from "vitest";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { delimiter, join, resolve } from "node:path";
import { createRequire } from "node:module";
import { InputScreen } from "../../src/domain/terminal-screen.js";
import { describeBlockedModal } from "../../src/domain/modal-descriptor.js";
import { providerTerminalActivity, terminalFallbackResult } from "../../src/domain/terminal-replay.js";
import { GrokProviderAdapter } from "../../src/providers/grok/session-adapter.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { recoverInitialInstruction } from "../../src/orchestration/session/recover-initial-instruction.js";
import type { SessionRecord } from "../../src/domain/session.js";

// Exercise the actual process boundary with a private executable. Neither user
// credentials nor the installed provider or broker participate.
const executable = String.raw`#!/usr/bin/env node
const input = require("node:readline").createInterface({input:process.stdin});
const assert = require("node:assert/strict");
const send = obj => console.log(JSON.stringify({jsonrpc:"2.0",...obj}));
assert.deepEqual(process.argv.slice(2),["--sandbox","read-only","--permission-mode","default","--no-memory","--no-subagents",
  "agent","--no-leader","--model","fixture-model","stdio"]);
assert.equal(process.env.GROK_WRITE_FILE,"0");
assert.equal(process.env.GROK_SANDBOX,"read-only");
let mode, pending, guarded=false, first=true;
function finish(id,text) {
  send({method:"session/update",params:{sessionId:"exact-id",update:{sessionUpdate:"agent_message_chunk",content:{type:"text",text}}}});
  send({id,result:{stopReason:"end_turn"}});
}
input.on("line", raw => {
  const {id,method,params,result} = JSON.parse(raw);
  if (method==="initialize") return send({id,result:{protocolVersion:1,agentCapabilities:{sessionCapabilities:{resume:{}}}}});
  if (method==="session/new" || method==="session/resume") {
    assert.equal(params.cwd,process.cwd());
    assert.equal(params.mcpServers.length,1);
    assert.deepEqual(params.mcpServers[0].args.slice(-3),["mcp","--actor-session","worker-id"]);
    mode = method==="session/new" ? "new" : "resumed";
    if (mode==="resumed") assert.equal(params.sessionId,"exact-id");
    return send({id,result:{sessionId:"exact-id",models:{currentModelId:"fixture-model"},
      modes:{currentModeId:"default",availableModes:[{id:"ask"}]}}});
  }
  if(method==="session/set_mode") {
    assert.deepEqual(params,{sessionId:"exact-id",modeId:"ask"});
    guarded=true;
    return send({id,result:{}});
  }
  if (id===91) {
    assert.deepEqual(result.outcome,{outcome:"selected",optionId:"allow"});
    return finish(pending,"granted once");
  }
  assert.equal(method,"session/prompt");
  assert.equal(params.sessionId,"exact-id");
  assert.ok(guarded);
  const prefix="Cyberdeck session instructions\nbound rules\n\nCurrent request\n";
  assert.equal(params.prompt[0].text.startsWith(prefix),first);
  if(first)params.prompt[0].text=params.prompt[0].text.slice(prefix.length);
  first=false;
  if (params.prompt[0].text==="first") {
    pending=id;
    return send({id:91,method:"session/request_permission",params:{sessionId:"exact-id",toolCall:{title:"Read README"},
      options:[{kind:"allow_always",optionId:"never"},{kind:"allow_once",optionId:"allow"},{kind:"reject_once",optionId:"deny"}]}});
  }
  if(params.prompt[0].text==="finish slowly"){
    return setTimeout(()=>finish(id,"delayed result"),150);
  }
  finish(id,mode+" "+params.prompt[0].text);
});
`;
const loader = createRequire(import.meta.url).resolve("tsx");

it("recovers only the orchestrator ACP end_turn for the launched brief, before UI escaping", async () => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "grok-orc-")));
  const id = randomUUID(), instructionId = randomUUID();
  const stateDirectory = join(cwd, "state");
  const adapter = new GrokProviderAdapter({ mcp: { nodePath: process.execPath, cliPath: resolve("src/cli.js") },
    stateDirectory, directory: join(cwd, "launch"),
    sourceEnvironment: { PATH: cwd + delimiter + process.env["PATH"], HOME: cwd } });
  const session = { id, provider: "grok", model: "fixture-model", cwd, sandbox: "read-only", generation: 1,
    kind: "orchestrator", approvalMode: "prompt", providerInstructions: "bound rules",
    initialInstructionId: instructionId, createdAt: new Date().toISOString() } as SessionRecord;
  const message = "Return the readiness token";
  const spec = adapter.buildLaunchSpec(session, message);
  const fixture = executable.replace('"worker-id"', JSON.stringify(id)).replace('assert.ok(guarded);',
    'assert.ok(guarded); require("node:fs").appendFileSync("prompts", "one\\n");')
    .replace('finish(id,mode+" "+params.prompt[0].text);', 'finish(id,"Grok> READY");');
  try {
    await writeFile(join(cwd, "grok"), fixture, { mode: 0o700 });
    await adapter.prepareLaunch(session);
    const store = new ThreadTranscriptStore(stateDirectory);
    await store.append({ sessionId: id, kind: "prompt", source: "orchestrator", text: message,
      data: { initial: true, instructionId, expectedTurn: 1 } });
    expect(await recoverInitialInstruction(session, store)).toMatchObject({ completed: false, unavailable: expect.any(String) });
    const child = spawn(spec.executable, ["--import", loader, resolve("src/providers/grok/host.ts"), ...spec.args.slice(1)],
      { cwd, env: spec.env, stdio: "pipe", timeout: 6000 });
    let output = "";
    child.stdout.on("data", chunk => {
      output += chunk;
      if (output.includes("quoted Grok> READY")) child.stdin.end();
    });
    const [exit, signal] = await once(child, "close");
    expect([exit, signal], output).toEqual([0, null]);
    expect(output).toContain("quoted Grok> READY");
    const read = () => new ThreadTranscriptStore(stateDirectory);
    for (const bad of [{ initialInstructionId: randomUUID() }, { generation: 2 }, { cwd: stateDirectory }, { provider: "antigravity" }]) {
      expect(await recoverInitialInstruction({ ...session, ...bad }, read())).toMatchObject({ completed: false });
    }
    expect(await recoverInitialInstruction(session, read())).toEqual({ completed: true });
    expect(await recoverInitialInstruction(session, read())).toEqual({ completed: true });
    expect((await read().readCompletionLedger(id)).turns).toMatchObject([{ text: "Grok> READY",
      data: { provider: "grok", nativeSessionId: "exact-id", instructionId, generation: 1, transport: "provider-native" } }]);
    expect(await readFile(join(cwd, "prompts"), "utf8")).toEqual("one\n");
  } finally { await rm(cwd, { recursive: true, force: true }); }
}, 12_000);

it.each([
  ["Sandbox could not be applied", "sandbox unavailable"],
  ["Authentication required", "requires login"],
])("refuses a session before the first prompt on a provider warning (%s)", async (warning, reason) => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "grok-warning-")));
  const adapter = new GrokProviderAdapter({
    mcp: { nodePath: process.execPath, cliPath: resolve("src/cli.js") },
    stateDirectory: join(cwd, "state"), directory: join(cwd, "launch"),
    sourceEnvironment: { PATH: cwd + delimiter + process.env["PATH"], HOME: cwd },
  });
  const session = { id: "worker-id", provider: "grok", model: "fixture-model", cwd, sandbox: "read-only",
    kind: "worker", approvalMode: "prompt", providerInstructions: "bound rules" } as SessionRecord;
  const spec = adapter.buildLaunchSpec(session, "must stay queued");
  const script = [
    "#!/usr/bin/env node",
    "process.stdin.on('data', chunk => require('node:fs').appendFileSync('input', chunk))",
    "process.stderr.write(" + JSON.stringify(warning.slice(0, 5)) + ")",
    "setTimeout(() => process.stderr.write(" + JSON.stringify(warning.slice(5) + " (sensitive diagnostic)") + "), 10)",
  ].join("\n");
  try {
    await writeFile(join(cwd, "grok"), script, { mode: 0o700 });
    await adapter.prepareLaunch(session);
    const child = spawn(spec.executable, ["--import", loader, resolve("src/providers/grok/host.ts"), ...spec.args.slice(1)],
      { cwd, env: spec.env, stdio: "pipe", timeout: 5000 });
    let output = "";
    child.stdout.on("data", chunk => { output += chunk; });
    child.stderr.on("data", chunk => { output += chunk; });
    const [exit, signal] = await once(child, "close");
    expect([exit, signal]).toEqual([1, null]);
    expect(output).toContain(reason);
    expect(output).not.toContain("sensitive diagnostic");
    expect(output).not.toContain("Grok>");
    expect(await readFile(join(cwd, "input"), "utf8")).not.toContain("session/prompt");
    await expect(readFile(join(cwd, "state/grok/bindings/worker-id.json"))).rejects.toMatchObject({ code: "ENOENT" });
  } finally { await rm(cwd, { recursive: true, force: true }); }
}, 10_000);

it("launches, answers a tool prompt once, steers and resumes after the host exits", async () => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(),"grok-process-")));
  const adapter = new GrokProviderAdapter({ mcp: { nodePath: process.execPath, cliPath: resolve("src/cli.js") },
    stateDirectory: join(cwd,"state"), directory: join(cwd, "launch"),
    sourceEnvironment: { PATH: cwd + delimiter + process.env["PATH"], HOME: cwd } });
  const session = { id:"worker-id", provider:"grok", model:"fixture-model", cwd, sandbox:"read-only",
    kind:"worker", approvalMode:"prompt", providerInstructions:"bound rules" } as SessionRecord;
  async function run(resume: boolean) {
    const spec = resume ? adapter.buildResumeSpec(session) : adapter.buildLaunchSpec(session, "first");
    await adapter.prepareLaunch(session);
    const child = spawn(spec.executable, ["--import",loader,resolve("src/providers/grok/host.ts"),...spec.args.slice(1)],
      { cwd, env: spec.env, stdio: "pipe" });
    const done = once(child, "close");
    let output = "";
    let errors = "";
    child.stdout.setEncoding("utf8").on("data", (chunk: string) => { output += chunk; });
    child.stderr.setEncoding("utf8").on("data", (chunk: string) => { errors += chunk; });
    const until = async (target: string) => {
      const deadline = Date.now()+5000;
      while (!output.includes(target) && child.exitCode === null && Date.now()<deadline) {
        await new Promise(resolve=>setTimeout(resolve,10));
      }
      expect(output, errors).toContain(target);
    };
    try {
      if (!resume) {
        await until("Grok Build permission");
        expect(providerTerminalActivity("grok",output)).toBe("needs-input");
        const dialog = describeBlockedModal("grok",output);
        expect(dialog.answers.map(o=>o.id)).toEqual(["approve","deny"]);
        child.stdin.write(adapter.submitInput("1"));
        child.stdin.write("1\r");
        await until("granted once");
      }
      await until("Grok>");
      expect(providerTerminalActivity("grok",output)).toBe("awaiting-input");
      const follow = (resume ? "new generation" : "another turn") + "\nsecond line 🧭";
      child.stdin.write(adapter.submitInput(follow));
      await until("second line 🧭");
      expect(output).toContain(resume ? "resumed new generation" : "new another turn");
      expect(terminalFallbackResult(output)).toEqual((resume ? "resumed " : "new ")+follow);
      const screen = new InputScreen();
      screen.append(output);
      expect(providerTerminalActivity("grok",output), JSON.stringify([output,screen.snapshot()?.text])).toBe("awaiting-input");
      if (!resume) {
        // A 501 reply may be received before Grok finishes rendering its
        // current turn. Steering can arrive in that precise window.
        child.stdin.write(Buffer.concat([
          adapter.submitInput("finish slowly"),
          adapter.submitInput("next queued instruction"),
          adapter.submitInput("second queued instruction"),
        ]));
        await until("second queued instruction");
        expect(output.match(/delayed result|next queued instruction|second queued instruction/gu))
          .toEqual(["delayed result", "next queued instruction", "second queued instruction"]);
        expect(terminalFallbackResult(output)).toBe("new second queued instruction");
      }
    } finally {
      child.stdin.end();
      const [code] = await done;
      await adapter.cleanupLaunch(session);
      expect(code, errors + output).toBe(0);
    }
  }
  try {
    await writeFile(join(cwd,"grok"),executable,{mode:0o700});
    await run(false);
    const path = join(cwd,"state/grok/bindings/worker-id.json");
    const binding = await readFile(path,"utf8");
    expect(JSON.parse(binding)).toMatchObject({nativeSessionId:"exact-id",cwd,model:"fixture-model"});
    await run(true);
    expect(await readFile(path,"utf8")).toBe(binding);
  } finally { await rm(cwd,{recursive:true,force:true}); }
}, 18_000);
