// node --import tsx native/broker/tests/oracles/p2-orch/generate.ts
// Provider registry, clock and randomness are simulated. The launch queue uses an in-memory repository. No socket.
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { chmod, mkdir, mkdtemp, readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { z } from "zod";
import { fleetMethods } from "../../../../../src/broker/server/fleet-methods.js";
import { agentMethods } from "../../../../../src/broker/server/agent-methods.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { WorkerPreferenceStore } from "../../../../../src/persistence/worker-preference-store.js";
import { InstructionQueue } from "../../../../../src/orchestration/instruction-queue.js";
import type { InstructionRecord } from "../../../../../src/domain/instruction.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { SessionCatalog } from "../../../../../src/orchestration/session/session-catalog.js";
import { OrchestratorManager } from "../../../../../src/orchestration/orchestrator-manager.js";
import { OrchestratorPeerService } from "../../../../../src/orchestration/orchestrator-peer-service.js";
import { StrigoiAdmission } from "../../../../../src/orchestration/strigoi-admission.js";
import { ORCHESTRATOR_GRANT_CAPABILITIES, orchestratorController, peerGrantCapabilities,
  OrchestratorBindingSchema } from "../../../../../src/domain/orchestrator.js";

const at = "2026-10-10T09:08:07.006Z";
const old = "2026-10-09T01:02:03.004Z";
const actor = "11111111-1111-4111-8111-111111111111";
const peer = "22222222-2222-4222-8222-222222222222";
const child = "33333333-3333-4333-8333-333333333333";
const cwd = "/repo:peer:internal";
const scope = { kind: "fleet" };
const workspace = { kind: "workspace", cwd };
const caps = [...ORCHESTRATOR_GRANT_CAPABILITIES];
const base = {
  key: "fleet", kind: "primary", sessionId: actor, provider: "claude", model: "opus", cwd,
  sandbox: "workspace-write", scope, grant: { subjectSessionId: actor, capabilities: caps, scope },
  createdAt: old, updatedAt: old,
};
const local = { ...base, key: "workspace:" + cwd, scope: workspace, grant: { ...base.grant, scope: workspace } };
const off = { ...base, grant: { ...base.grant, capabilities: ["thread.list"] } };
const legacy = {
  ...base, kind: undefined, key: "fleet:peer:" + peer, sessionId: peer,
  grant: { ...base.grant, subjectSessionId: peer, capabilities: ["worker.start.cursor","orchestrator.create","thread.read"] },
  createdBy: { sessionId: actor, depth: 14 },
};
const resident = { ...base, kind: "resident", key: "resident:strigoi", provider: "codex",
  model: "gpt-5.6-sol", resident: { name: "strigoi", incarnation: 1 } };
const active = { id: actor, executionState: "active", kind: "orchestrator", exitCode: null };
const approval = { kind: "standing", quote: "  yes 🚦  \n", channel: "other", grantedAt: "2026-10-09T04:02:03+03:00" };
const request = { actorSessionId: actor, cwd, provider: "claude", model: " opus ", effort: "max",
  name: " peer ", reason: " review ", approval, mutationId: "try-1", projectRoot: null };
const bindingsPath = "orchestration/bindings.jsonl";
const prefPath = "preferences/workers.jsonl";
const residentPath = "orchestration/strigoi/records.jsonl";
const log = (...rows: unknown[]) => rows.map(row => JSON.stringify(row) + "\n").join("");
const fable = "orchestrator.fableWorkers", toggle = "orchestrator.peerCreate";
const reset = "orchestrator.reset", caveman = "orchestrator.cavemanWorkers", create = "agent.orchestrator.create";
type Call = [string, unknown];
type Scenario = {
  name: string; bindings?: unknown[]; sessions?: unknown[]; calls: Call[];
  runtime?: "unavailable" | "spawn-error" | "rollback-error" | "revoke" | "refresh" | "queue";
  files?: Record<string,string>; resident?: boolean | "suspended" | "evidence" | "sealed" | "frozen";
};
const createCases: Scenario[] = [
  { name: "accept-retry-restart", calls: [[create, request], [create, request], ["restart", {}],
    [create, {...request, approval: undefined, model:"sonnet"}]] },
  { name: "legacy-peer-lineage", bindings: [base,legacy], sessions: [{...active,id:peer}],
    calls: [[create,{...request,actorSessionId:peer,scope:"workspace",projectRoot:cwd}]] },
  { name: "code-point-bounds", calls:[[create,{...request,approval:{...approval,quote:"😀".repeat(251)},mutationId:"⚙️".repeat(50)+"😀".repeat(100)}]] },
  { name:"stale-resident",resident:true,bindings:[],sessions:[{...active,generation:2}],calls:[[create,request]] },
  { name:"suspended-resident",resident:"suspended",bindings:[],calls:[[create,request]] },
  { name:"recovering-resident",resident:"sealed",bindings:[],calls:[[create,request]] },
  { name:"held-resident",resident:"evidence",bindings:[],calls:[[create,request]] },
  { name:"frozen-resident",resident:"frozen",bindings:[],calls:[[create,request]] },
  { name:"resident-creates",resident:true,bindings:[],calls:[[create,request]] },
  { name: "no-actor", bindings: [], calls: [[create, request]] },
  { name: "inactive", sessions: [{...active,exitCode:1}], calls: [[create,request]] },
  { name: "approval-required-retry", calls: [[create,{...request,approval:undefined}],
    [create,{...request,approval:{quote:" \t\ufeff "}}], [create,request]] },
  { name: "no-grant", bindings:[off], calls: [[create,request]] },
  { name: "scope-off", bindings:[off,legacy], sessions:[{...active,id:peer}],
    calls:[[create,{...request,actorSessionId:peer}]] },
  { name: "workspace", bindings:[local], calls:[[create,request],
    [create,{...request,scope:"workspace",cwd:"/other"}], [create,{...request,scope:"workspace"}]] },
  { name: "receipt-refresh",runtime:"queue",calls:[[create,{...request,brief:"first turn"}],[create,request]] },
  { name: "brief-native",runtime:"queue",calls:[[create,{...request,brief:" first turn "}],
    [create,request],["restart",{}],[create,request]] },
  { name: "brief-cursor",runtime:"queue",calls:[[create,{...request,provider:"cursor",model:"kimi-k3-max",
    effort:undefined,brief:"first turn"}],[create,request]] },
  { name: "brief-unavailable", calls:[[create,{...request,brief:"first turn"}]] },
  { name: "unsupported", calls: [[create,{...request,provider:"other"}],[create,request],
    [create,{...request,mutationId:"effort",effort:"ultra"}],
    [create,{...request,mutationId:"cursor",provider:"cursor",model:"kimi-k3-max"}]] },
  { name: "runtime-unavailable", runtime:"unavailable", calls:[[create,request],[create,request]] },
  { name: "depth-overflow", runtime:"unavailable",
    bindings:[{...base, createdBy:{sessionId:peer,depth:Number.MAX_SAFE_INTEGER}}],
    calls:[[create,request],[create,request]] },
  { name: "depth-max", bindings:[{...base, createdBy:{sessionId:peer,depth:Number.MAX_SAFE_INTEGER-1}}],
    calls:[[create,request]] },
  { name: "rollback-error", runtime:"rollback-error", calls:[[create,request],[create,request]] },
  { name: "rollback", runtime:"spawn-error", calls:[[create,request],[create,request]] },
  { name: "revoked-before-activation", runtime:"revoke", calls:[[create,request]] },
  { name: "grant-refreshed", runtime:"refresh", calls:[[create,{...request,provider:"codex",
    model:"gpt-5.6-terra", effort:"ultra", approval:{...approval,kind:"per-create",quote:"ok\ud800"}}]] },
  { name:"invalid", bindings:[], calls:[[create,{provider:"!",model:" ",scope:0,projectRoot:2,approval:{quote:1,grantedAt:"invalid"}}],
    [create,{...request,approval:{...approval,quote:"😀".repeat(251)},projectRoot:"relative"}],
    [create,{...request,approval:{...approval,quote:"X".repeat(501)},mutationId:"Y".repeat(201)}],
    [toggle,{cwd:"",enabled:0,sessionId:"hi",scope:"all"}],[reset,null],[caveman, {enabled:"yes"}]] },
];
const upper = "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF";
const pref = {recordType:"worker.preferences",eventId:upper,persistedAt:old,preferences:{caveman:true}};
const fleetCases: Scenario[] = [
  {name:"binding-invalid-uuid",bindings:[{...base, sessionId:upper}],calls:[[fable,{cwd,enabled:true}]]},
  {name:"binding-provider",bindings:[{...base,provider:"!"}],calls:[[fable,{cwd}],[fable,{cwd,enabled:true}]]},
  {name:"binding-order",bindings:[{...base,sessionId:upper,provider:"!",cwd:""}],calls:[[fable,{cwd,enabled:true}]]},
  {name:"preference-invalid-uuid",bindings:[],files:{[prefPath]:log(pref)},calls:[[caveman,{enabled:false}]]},
  {name:"preference-valid-uuids",bindings:[],files:{[prefPath]:log({...pref,eventId:upper.toLowerCase()},
    {...pref,eventId:"FFFFFFFF-FFFF-4FFF-AFFF-FFFFFFFFFFFF"})},calls:[[caveman,{}]]},
  {name:"preference-not-directory",bindings:[],files:{preferences:"file"},calls:[[caveman,{enabled:true}]]},
  {name:"binding-not-directory",bindings:[],files:{orchestration:"file"},calls:[[fable,{cwd,enabled:true}]]},
  { name:"grants", calls:[[toggle,{cwd}], [fable,{cwd,enabled:true}], [fable,{cwd,enabled:true}],
    [toggle,{cwd,enabled:false}], [toggle,{cwd}], [fable,{cwd,enabled:false}], [toggle,{cwd,enabled:true}]] },
  { name:"legacy", bindings:[legacy], sessions:[], calls:[[toggle,{cwd,sessionId:peer,enabled:false}],
    [fable,{cwd,sessionId:peer,enabled:true}], [reset,{cwd,sessionId:peer}], [reset,{cwd,sessionId:peer}]] },
  { name:"caveman", bindings:[], calls:[[caveman,{}],[caveman,{enabled:true}],
    [caveman,{enabled:true}],[caveman,{}],[caveman,{enabled:false}]] },
  { name:"caveman-corrupt", bindings:[], files:{[prefPath]:"\n \n{}\n"},calls:[[caveman,{enabled:true}]] },
  { name:"caveman-tail", bindings:[], files:{[prefPath]:'{"torn":'},calls:[[caveman,{enabled:true}],[caveman,{}]] },
  { name:"binding-tail", files:{[bindingsPath]:log(base)+'{"torn":'},calls:[[reset,{cwd}]] ,sessions:[] },
  { name:"absent",bindings:[],calls:[[fable,{cwd}], [toggle,{cwd,scope:"workspace",enabled:true}],
    [toggle,{cwd,sessionId:actor}], [reset,{cwd}]] },
  { name:"active", calls:[[reset,{cwd}]] },
  { name:"starting",sessions:[{...active,executionState:"starting"}],calls:[[reset,{cwd}]] },
  { name:"reset",bindings:[local,base],sessions:[],calls:[[reset,{cwd,scope:"workspace"}],
    [reset,{cwd,scope:"workspace"}], [toggle,{cwd}], [reset,{cwd,sessionId:actor}], [fable,{cwd}]] },
  { name:"bad-resident-unrelated",files:{[residentPath]:"{}\n"},calls:[[fable,{cwd,enabled:true}]] },
  { name:"resident",resident:true,bindings:[],calls:[[reset,{cwd,sessionId:actor}],[toggle,{cwd,sessionId:actor}]] },
  { name:"conflict",resident:true,calls:[[toggle,{cwd,enabled:false}],[reset,{cwd}]] },
  { name:"invalid-peer",bindings:[{...base,kind:"peer"}],calls:[[toggle,{cwd}]] },
];
let serial=0;
const originalRandom=crypto.randomUUID;
const originalISO=Date.prototype.toISOString;
async function tree(root:string, relative=""):Promise<unknown[]> {
  const result:unknown[]=[];
  for(const name of (await readdir(join(root,relative))).sort()) {
    const path=join(relative,name);
    const info=await stat(join(root,path));
    const mode=info.mode & 0o7777;
    if(info.isDirectory()) result.push({path,mode},...await tree(root,path));
    else result.push({path,mode,body:await readFile(join(root,path),"utf8")});
  }
  return result;
}
async function run(s: Scenario) {
  const root=await mkdtemp(join(tmpdir(),"orch-oracle-"));
  try {
    const bindings=s.bindings??[base];
    const files={...(bindings.length?{[bindingsPath]:log(...bindings)}:{}),...s.files};
    const sessions=s.sessions??[active];
    const store=new OrchestratorStore(root);
    if(s.resident) await store.strigoi.compareAndSwap(0,"initial",{
      schemaVersion:1, revision:1, desired:"enabled",incarnation:1,activeGeneration:1,
      selection:{provider:"codex",model:"gpt-5.6-sol",cwd},
      activeBinding:OrchestratorBindingSchema.parse(resident), retainedSessionIds:[],updatedAt:old,
    });
    if(s.resident==="suspended" || s.resident==="evidence" || s.resident==="sealed") {
      const current=await store.strigoi.read();
      await store.strigoi.compareAndSwap(1,"hold",{
        ...current, revision:2,
        ...(s.resident==="suspended" ? {desired:"suspended"} as const : {}),
        ...(s.resident==="evidence" ? {hold:{code:"continuity-evidence-unavailable",detail:"held",sourceIds:[]}} : {}),
        ...(s.resident==="sealed" ? {transition:{id:"cutover",expectedIncarnation:1,reason:"test",phase:"sealed",attempts:0}} as const : {}),
      });
    }
    for(const [path,body] of Object.entries(files)) {
      await mkdir(dirname(join(root,path)),{recursive:true,mode:0o700});
      await writeFile(join(root,path),body,{mode:0o600});
      if(s.name==="grants") await chmod(join(root,path),0o644);
    }
    const before=await tree(root);
    serial=0;
    const registry={
      get(id:string) {
        const session=sessions.find((row:any)=>row.id===id);
        if(!session) throw new Error("session missing");
        return session;
      },
      async start(p:any,_prompt:unknown,activate:any,_instruction:unknown,admit:any) {
        if(s.runtime==="unavailable") new SessionCatalog({adapters:{}} as never).requireAdapter(p.provider);
        if(s.runtime==="revoke") await manager.peerCreate({cwd,scope:"fleet",enabled:false});
        if(s.runtime==="refresh") await manager.fableWorkers({cwd,scope:"fleet",enabled:true});
        const started={...active,id:child,name:p.name,projectRoot:p.projectRoot};
        await admit(async()=>{
          await activate(started);
          if(s.runtime==="rollback-error") {
            await rename(join(root,bindingsPath),join(root,"saved"));
            await mkdir(join(root,bindingsPath),{mode:0o700});
          }
          if(s.runtime==="spawn-error" || s.runtime==="rollback-error") throw Object.assign(new Error("spawn failed"),{code:"EXECUTOR_UNAVAILABLE"});
        });
        return started;
      }
    };
    const manager=new OrchestratorManager(registry as never,store,new WorkerPreferenceStore(root));
    const records:InstructionRecord[]=[];
    const queue=new InstructionQueue(registry as never,store,{
      list:async()=>records,put:async(record:InstructionRecord)=>{records.push(record);},
    });
    const strigoi=new StrigoiAdmission(store.strigoi,store,registry as never);
    if(s.resident==="frozen") await strigoi.freeze({sessionId:actor,incarnation:1,generation:1});
    const peers=()=>new OrchestratorPeerService({
      ...(s.runtime!=="queue"?{}:{instructions:{
        prepareLaunch:queue.prepareLaunch.bind(queue),
        list:queue.list.bind(queue),
        flush:async()=>{throw new Error("offline");},
      }}),
      registry:registry as never,bindings:store,manager, audit:new Journal(root),
      strigoi,
    });
    const options={orchestrators:manager,orchestratorPeers:peers()};
    const calls=[];
    for(const [method,params] of s.calls) {
      if(method==="restart") { options.orchestratorPeers=peers(); calls.push({method}); continue; }
      const handler=agentMethods[method]??fleetMethods[method]!;
      try {
        const result=await handler({options} as never,{} as never,{params} as never);
        calls.push({method,params,response:{result}});
        if(s.name==="receipt-refresh" && records[0]) records[0].status = "rendered";
        // Restore the journal so the retry can pass Strigoi admission before replay.
        if(s.runtime==="rollback-error" && calls.length===1) {
          await rm(join(root,bindingsPath),{recursive:true});
          await rename(join(root,"saved"),join(root,bindingsPath));
        }
      } catch(e:any) {
        const code=e instanceof z.ZodError?"INVALID_REQUEST":e.code??"INTERNAL_ERROR";
        calls.push({method,params,response:{error:{code,message:e.message}}});
      }
    }
    const fixture={name:s.name,at,child,sessions,runtime:s.runtime,...(s.resident==="frozen"?{frozen:true}:{}),before,calls,after:await tree(root)};
    // Keep path-bearing errors comparable, including the embedded result audit.
    return JSON.parse(JSON.stringify(fixture).replaceAll(root,"<root>"));
  } finally {await rm(root,{recursive:true,force:true});}
}
try {
  crypto.randomUUID=()=>`aaaaaaaa-aaaa-4aaa-8aaa-${String(++serial).padStart(12,"0")}`;
  syncBuiltinESMExports();
  Date.prototype.toISOString=()=>at;
  const rows=[];
  for(const s of [...fleetCases,...createCases]) rows.push(await run(s));
  await writeFile(new URL("expected.jsonl",import.meta.url),log(...rows));
  const identities=[base,legacy,resident,local,{...local,key:"workspace:"+"😺".repeat(155)},
    {...legacy,key:"workspace:"+"a".repeat(160)+"🚦".repeat(80)+":peer:"+peer}].map(raw=>{
      const binding=OrchestratorBindingSchema.parse(raw);
      return {binding,controller:orchestratorController(binding),grant:peerGrantCapabilities(binding.grant.capabilities)};
    });
  await writeFile(new URL("controllers.jsonl",import.meta.url),log(...identities));
  console.log(`Generated ${rows.length} store scenarios and ${identities.length} controller identities`);
} finally {
  Date.prototype.toISOString=originalISO;
  crypto.randomUUID=originalRandom;
  syncBuiltinESMExports();
}
