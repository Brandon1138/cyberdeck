import { describe, expect, it } from "vitest";
import { GROK_INITIALIZE, grokListingEnvironment, grokModelCatalog } from "../../src/orchestration/grok-model-catalog.js";
import { WorkerCapabilityCatalog } from "../../src/orchestration/worker-capability-catalog.js";
import { validateWorkerSelection } from "../../src/orchestration/worker-capabilities.js";
import { orchestratorCatalog, orchestratorModelEfforts } from "../../src/orchestration/orchestrator-catalog.js";

const frame = (availableModels: unknown[]) => JSON.stringify({
  jsonrpc: "2.0", id: 1, result: { protocolVersion: 1, _meta: { modelState: { availableModels } } },
});
const choice = (value: string) => ({ value, id: value });
const lowOnly = { modelId: "sample-high", _meta: { supportsReasoningEffort: true,
  reasoningEfforts: [choice("low"), choice("no-such-effort"), choice("low"), { id:"xhigh", value:"max" }] } };
const noSelector = { modelId:"sample" };
const highOnly = { modelId: "sample:2", _meta: { supportsReasoningEffort: true, reasoningEfforts: [choice("high")] } };

describe("Grok Build reasoning choices", () => {
  it("uses a single initialize request, has no cross-provider credentials and disables imported MCP and hooks", () => {
    expect(JSON.parse(GROK_INITIALIZE)).toMatchObject({method:"initialize", params:{protocolVersion:1}});
    expect(GROK_INITIALIZE.trim().split("\n")).toHaveLength(1);
    const env = grokListingEnvironment({ HOME: "/home/user", PATH: "/bin", GROK_REMOTE_CONTROL: "1",
      GH_TOKEN: "private", OPENAI_API_KEY: "private", NODE_OPTIONS: "private", GROK_CLAUDE_MCPS_ENABLED:"1" });
    expect(env).toMatchObject({HOME:"/home/user",PATH:"/bin",GROK_REMOTE_CONTROL:"0",
      GROK_CLAUDE_MCPS_ENABLED:"0", GROK_CURSOR_HOOKS_ENABLED:"0"});
    expect(Object.values(env)).not.toContain("private");
  });
  it("requires a unique response and model, then considers only supported, recognized choices", () => {
    const packet=frame([lowOnly, highOnly, noSelector, {modelId:"default"}, {modelId:"constructor"},
      {modelId:"--flag"}, null, {modelId:"a b"}, {modelId:"off", _meta:{...lowOnly._meta,supportsReasoningEffort:false}}]);
    expect(grokModelCatalog('{"jsonrpc":"2.0","method":"notice"}\n'+packet)).toEqual([
      { id:"sample-high", efforts:["low"] }, { id:"sample:2", efforts:["high"] },
      { id:"sample", efforts:[] }, { id:"off", efforts:[] },
    ]);
    for (const bad of [frame([lowOnly, lowOnly]), packet+"\n"+packet, "not json", "{}", packet.replace('"id":1','"id":5'),
      packet.replace('"protocolVersion":1','"protocolVersion":6'), packet.replace('"result":','"error":null,"result":')]) {
      expect(grokModelCatalog(bad)).toEqual([]);
    }
  });
  it("keeps per-model choices for workers and peers, even if the ID itself ends in an effort", async () => {
    const entries = await new WorkerCapabilityCatalog({probe:{
      list: async provider => provider === "grok"
        ? {models:grokModelCatalog(frame([lowOnly,highOnly,noSelector]))} : {unavailable:"fixture"},
    }}).resolve();
    const grok = entries.find(c=>c.provider==="grok")!;
    expect(grok.efforts).toEqual(["low","high"]);
    const orc = orchestratorCatalog(entries).find(c=>c.provider==="grok")!;
    expect(orchestratorModelEfforts(orc,"sample-high")).toEqual(["native-default","low"]);
    expect(orchestratorModelEfforts(orc,"sample:2")).toEqual(["native-default","high"]);
    expect(orchestratorModelEfforts(orc,"sample")).toEqual(["native-default"]);
    for (const model of grok.models) {
      expect(validateWorkerSelection({provider:"grok",model},entries)).toEqual({ok:true});
      for (const effort of ["low","high","xhigh"] as const) {
        expect(validateWorkerSelection({provider:"grok",model,effort},entries).ok)
          .toBe(orchestratorModelEfforts(orc,model).includes(effort));
      }
    }
  });
});
