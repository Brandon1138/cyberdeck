// Run from the repository root with node --import tsx. No broker, provider or socket.
import { fixes, mutate } from "./fixes.js";
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { mock } from "node:test";
import { dirname, join } from "node:path";
import { tmpdir } from "node:os";
import { mkdir, mkdtemp, readFile, readdir, rm, lstat, readlink, writeFile } from "node:fs/promises";
import { z } from "zod";
import { OrchestratorAttentionSchema } from "../../../../../src/domain/orchestrator-attention.js";
import { composeStrigoiEvidence } from "../../../../../src/persistence/strigoi-evidence-runtime.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { SessionCatalog } from "../../../../../src/orchestration/session/session-catalog.js";
import { NativeSourceError } from "../../../../../src/persistence/native-source-observation.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { retainEvidenceReferences, withEvidenceDeletion } from "../../../../../src/persistence/strigoi-evidence-deletion.js";
import { StrigoiAdmission } from "../../../../../src/orchestration/strigoi-admission.js";
import { StrigoiControl } from "../../../../../src/orchestration/strigoi-control.js";
import { StrigoiLifecycle } from "../../../../../src/orchestration/strigoi-lifecycle.js";
import { StrigoiLegacyRetirement } from "../../../../../src/orchestration/strigoi-legacy-retirement.js";
import { StrigoiContinuity } from "../../../../../src/orchestration/strigoi-continuity.js";
import { StrigoiSuccession } from "../../../../../src/orchestration/strigoi-succession.js";
import { strigoiMethods } from "../../../../../src/broker/server/strigoi-methods.js";
import { StrigoiTurns } from "../../../../../src/orchestration/strigoi-turns.js";
import { StrigoiDemand } from "../../../../../src/orchestration/strigoi-demand.js";
import { StrigoiAdoptionSchema, type StrigoiState } from "../../../../../src/domain/strigoi.js";

const at = "2026-12-15T00:00:00.123Z";
const uuid = (n: number) => "10000000-0000-4000-8000-" + String(n).padStart(12, "0");
const actor = uuid(1), other = uuid(2);
const records = "orchestration/strigoi/records.jsonl";
const checkpoint = "agent.strigoi.checkpoint", acknowledge = "agent.strigoi.acknowledge";
const session = { provider: "codex", cwd: "/work", detached: true, sandbox: "read-only", kind: "orchestrator",
  id: actor, generation: 3, createdAt: at, updatedAt: at, executionState: "exited", attachmentState: "detached",
  pid: 0, exitCode: 0, childIds: [] };
const configured: StrigoiState = { schemaVersion: 1, revision: 1, desired: "enabled",
  selection: { provider: "codex", model: "test", cwd: "/work" }, incarnation: 0, retainedSessionIds: [], updatedAt: at };
const active: StrigoiState = { ...configured, activeGeneration: 3, incarnation: 1, retainedSessionIds: [actor],
  activeBinding: { key: "resident:strigoi", kind: "resident", sessionId: actor, provider: "codex", cwd: "/work",
    sandbox: "read-only", scope: {kind:"fleet"}, grant: {subjectSessionId:actor,capabilities:["thread.read","thread.enqueue"],scope:{kind:"fleet"}},
    resident: {name:"strigoi",incarnation:1},createdAt:at,updatedAt:at } };
const json = JSON.stringify;
const line = (v: unknown) => json(v) + "\n";
const sha = (s: string) => crypto.createHash("sha256").update(s).digest("hex");
type Entry = { mode: number, link?: string, body?: string, base64?: string };
async function tree(root: string) {
  const result: Record<string,Entry> = {};
  async function walk(prefix: string) {
    for (const name of (await readdir(join(root,prefix))).sort()) {
      const file = join(prefix,name), full = join(root,file);
      const info = await lstat(full);
      const entry: Entry = { mode: info.mode & 0o777 };
      result[file] = entry;
      if (info.isSymbolicLink()) entry.link=await readlink(full);
      else if (info.isDirectory()) await walk(file);
      else {
        const bytes = await readFile(full), text = bytes.toString("utf8");
        if (Buffer.from(text).equals(bytes)) entry.body = text.replaceAll(root,"$ROOT");
        else entry.base64 = bytes.toString("base64");
      }
    }
  }
  await walk("");
  return result;
}

let sequence = 100;
const original = crypto.randomUUID;
mock.timers.enable({ apis:["Date"], now:Date.parse(at) });
// Only production IDs retained on disk/wire enter the deterministic sequence.
// Node's temporary/scratch file names and private locks are intentionally independent.
crypto.randomUUID = function () {
  const frame = new Error().stack?.split("\n")[2] ?? "";
  return (/strigoi-(?:methods|packets|store|succession|evidence-runtime)\.ts/.test(frame) ||
    /artifact-store\.ts/.test(frame) && !frame.includes("atomicWrite")) ?
    uuid(++sequence) as ReturnType<typeof original> : original();
};
syncBuiltinESMExports();

async function scenario(name: string, initial?: StrigoiState) {
  sequence=100;
  const root = await mkdtemp(join(tmpdir(),"p2-strigoi-"));
  const file = async (path:string,body:string|Buffer) => {
    await mkdir(dirname(join(root,path)),{recursive:true,mode:0o700});
    await writeFile(join(root,path),body,{mode:0o600});
  };
  try {
    const evidence = composeStrigoiEvidence(root);
    const {orchestratorStore:bindings,packets,sources,archive}=evidence;
    const repository=bindings.strigoi;
    if(initial) await repository.compareAndSwap(0,"initial",initial);
    if(initial?.activeBinding) await file("sessions/catalog.jsonl",line({schemaVersion:1,recordType:"session.snapshot",
      eventId:uuid(20),persistedAt:at,record:name==="gates"?{...session,executor:"host",pid:12345,exitCode:-1,
        codexActorMarker:true,launchRecord:{mode:"launch",transport:"pty",resolvedAt:at,executable:"node",cwd:"/work",
          args:["/work/providers/codex/remote-mcp-launch.js","--actor-session",actor,"--remote","unix://"],
          cyberdeckEnv:{},inheritedEnvCount:0,truncated:false}}:session}));
    if(name==="torn") await file(records,Buffer.concat([await readFile(join(root,records)),Buffer.from([123,34,120,0,255,226,130])]));
    if(name==="continuity"){
      await file("threads/semantic-transcript.jsonl",line({id:uuid(10),sessionId:actor,cursor:1,kind:"lifecycle",source:"broker",
        occurredAt:at,text:"π\nstart",data:{count:1e-7,edge:"\ud800"}}));
      await file("orchestration/instructions.jsonl",line({id:uuid(11),actorSessionId:actor,targetSessionId:other,message:"read",
        status:"queued",createdAt:at,updatedAt:at,messageId:uuid(12),hop:0}));
      await file("orchestration/workflow-runs.jsonl",line({id:uuid(13),ownerSessionId:other,name:"  plan ",participantSessionIds:[actor],
        status:"active",limits:{},messageCount:1,turnCount:1,createdAt:at,updatedAt:at}));
      await file("orchestration/workflow-messages.jsonl",line({id:uuid(14),cursor:1,runId:uuid(13),messageId:uuid(15),fromSessionId:actor,
        toSessionId:other,text:" hi ",hop:0,createdAt:at}));
    }
    const author={sessionId:actor,incarnation:1,generation:3};
    if(name==="observations"){
      const map=json(["a".repeat(64),"b".repeat(64)]);
      const {descriptor}=await evidence.artifactStore.write({name:"map.json",logicalKind:"strigoi-recovery-source-map",
        mediaType:"application/json",content:map});
      const intent="Instruction\nSTRIGOI_RECOVERY_SOURCE_IDS "+json({artifactId:descriptor.id,sha256:sha(map)});
      const reply={identity:author,packetHash:sha("p"),coverageId:uuid(97),handledSourceIndices:[1,0],
        account:"Summarized",recovery:{version:1}};
      const event=(n:number,kind:string,text:string,data:object,source="broker")=>({
        id:uuid(800+n),cursor:n,sessionId:actor,occurredAt:at,kind,source,text,data});
      const instruction=(n:number,id:string,kind:string,text:string,extra:object={})=>event(n,"instruction",text,
        {instructionId:id,generation:3,successionKind:kind,instructionState:"queued",...extra});
      const rendered=(n:number,id:string,turn:number)=>instruction(n,id,"adoption","",{instructionState:"rendered",expectedTurn:turn});
      const turn=(n:number,num:number,text:string)=>event(n,"turn",text,{turnNumber:num,transport:"provider-native"},"provider");
      const original=instruction(1,"adopt","adoption",intent,{storageOriginalLength:intent.length});
      await archive.capture("instruction","thread:"+original.id,original,[actor]);
      await file("threads/semantic-transcript.jsonl",[
        {...original,text:"elided"},rendered(2,"adopt",1),turn(3,1,"```json\n"+json(reply)+"\n```"),
        instruction(4,"checkpoint","checkpoint","summarize"),rendered(5,"checkpoint",2),turn(6,2,json({checkpoint:"short"})),
        instruction(7,"ambiguous","checkpoint","pending"),
        instruction(8,"refused","checkpoint","",{successionOutcome:"terminated"}),
        instruction(9,"bad","adoption",intent),rendered(10,"bad",3),turn(11,3,json({...reply,handledSourceIndices:[2]})),
        event(12,"prompt","human input",{},"human"),
      ].map(line).join(""));
    }
    if(name==="legacy"||name.startsWith("legacy_")){
      const write=async(kind:string,value:unknown)=>{
        const content=json(value);
        const artifact=await evidence.artifactStore.write({name:kind+".json",logicalKind:kind,mediaType:"application/json",content});
        return {artifactId:artifact.descriptor.id,sha256:sha(content)};
      };
      const a=await packets.copy({kind:"turn",id:"a",revision:"0"},"text A",[actor]);
      const b=await packets.copy({kind:"turn",id:"b",revision:"1"},"text B",[actor]);
      const next=await write("strigoi-inventory",{sources:b});
      const inventory=await write("strigoi-inventory",{sources:a,next});
      const coverageId=uuid(65);
      const ref=await write("strigoi-packet",{schemaVersion:1,author,createdAt:at,prose:"legacy",coverageId,sourceCount:2,inventory});
      await repository.compareAndSwap(1,"v1",{...active,revision:2,latestPacket:{...ref,coverageId}});
    }
    if(name==="startup") await file("orchestration/strigoi/sources.json.initialized","2\n");
    if(name==="inventory"){
      sequence=700;
      const base=await packets.copy({kind:"turn",id:"original",revision:"0"},"baseline",[actor]);
      await file("orchestration/strigoi/sources.json",line({schemaVersion:1,sources:base,sha256:sha(json(base))}));
      await file("orchestration/strigoi/sources.json.initialized","1\n");
      const controllerId="orchestrator:resident:strigoi";
      // Reuse a single synthetic R2 event and subject, with its creator changed
      // so relevance depends exclusively on the resident controller grant.
      const path=join(import.meta.dirname,"../../fixtures/store/ts/orchestration/worker-coordination-v1.jsonl");
      const row=JSON.parse((await readFile(path,"utf8")).split("\n")[1]!);
      const subject=row.subjects[0];
      subject.origin.creatorControllerId=controllerId;
      await file("orchestration/worker-coordination-v1.jsonl",line({schemaVersion:1,
        recordType:row.recordType,transactionId:row.transactionId,persistedAt:at,subjects:[subject],events:[row.events[0]]}));
      const captured=[{sessionId:other,eventOrdinal:1,completionTurn:0,truthKey:"a".repeat(64)}];
      const wait={schemaVersion:1,controllerId,actorSessionId:actor,bindingKey:"resident:strigoi",epoch:uuid(72),
        armMutationId:uuid(73),armRequestHash:"a".repeat(64),statement:{objective:" check ",targets:[{sessionId:other,completionTarget:1}],nextAction:" update "},
        authorities:[{sessionId:other,leaseVersion:1,cwd:"/work"}],status:"armed",recovery:"ready",armedAt:at,updatedAt:at,
        actorTurnFloor:0,snapshotId:"b".repeat(64),coverage:{captured,evaluated:[],noticed:[],submitted:[],consumed:[]},
        gaps:[],readSequence:0,receipts:[]};
      await file("orchestration/attention-v1/"+sha(controllerId)+".json",line(wait));
    }
    const sessions=new SessionStore(root);
    const rows=await sessions.load();
    const catalog=new SessionCatalog({} as never);
    for(const record of rows) catalog.sessions.set(record.id,{record} as never);
    const registry={get:(id:string)=>catalog.requireRuntime(id).record,ownsProcess:()=>false} as never;
    const admission=new StrigoiAdmission(repository,bindings,registry);
    const options={repository,bindings,admission,registry,verifyContinuity:evidence.verify,manager:{} as never};
    const lifecycle=new StrigoiLifecycle(options);
    lifecycle.wakeSuccession=()=>{}; // Explicit offline runtime seam. Never launch or schedule a provider.
    const transcripts=new ThreadTranscriptStore(root);
    // TS broker startup hydrates worker ledgers before any turn observation.
    if(name==="observations") await transcripts.init();
    if(name==="native"){
      // A prior copy cannot prove a currently inaccessible binding is missing.
      // Inject the provider outcome without resolving any transcript path.
      sequence=700;
      await file("threads/codex-conversations/"+actor+".json","{}");
      await archive.capture("turn","native:"+actor+":msg",{text:"original"},[actor]);
      transcripts.captureOriginalContext=async()=>{throw new NativeSourceError("source-error","STRIGOI_NATIVE_SOURCE_UNAVAILABLE")};
    }
    sources.attach(transcripts,()=>sessions.load());
    const observer=new StrigoiTurns(registry,{read:transcripts.read.bind(transcripts)} as never,
      evidence.turnPrompt,evidence.turnEvents,evidence.resolveRecoverySourceMap);
    const demand=(workers:unknown[])=>new StrigoiDemand({repository,transcripts,waits:()=>evidence.attentionStore.list(),
      subjects:()=>workers as never,completionTurns:async()=>2}).evidence(author);
    const continuity=new StrigoiContinuity({...options,packets,sources});
    const succession=new StrigoiSuccession({...options,lifecycle,continuity,packets,sources,turns:{} as never});
    const control=new StrigoiControl({...options,lifecycle,continuity,succession,
      legacyRetirement:new StrigoiLegacyRetirement(options),delivery:{} as never,validateSelection:async()=>{}});
    if(fixes.includes(name)){
      await mutate(root,name,actor,at,uuid);
      if(name==="ordinals") await transcripts.init();
    }
    const before=await tree(root), steps:unknown[]=[];
    sequence=100;
    async function run(method:string,params:Record<string,unknown>,unchanged=false) {
      const old=unchanged ? json(await tree(root)) : undefined;
      let outcome;
      try{
        const result=method==="cas" ? await repository.compareAndSwap(params.expected as number,params.id as string,params.next as StrigoiState)
          : method==="observe" ? await observer.observe(params.id as string,author)
          : method==="demand" ? await demand(params.workers as unknown[])
          : method==="startup" ? (await evidence.startup(new ThreadTranscriptStore(root),sessions)).skipDestructiveRetention
          : method==="prompt" ? (await evidence.turnPrompt(params.kind as "adoption"|"checkpoint",author,(await repository.read()).latestPacket)).replaceAll(root,"$ROOT")
          : method==="retain" ? await retainEvidenceReferences(root,params.ids as string[])
          : method==="delete" ? await withEvidenceDeletion(root,other,async()=>{},async()=>{})
          : await strigoiMethods[method]!({options:{strigoi:control}} as never,{} as never,{params} as never);
        outcome={result:result??null};
      }catch(error){
        const e=error as Error & {code?:string};
        outcome={error:{code:e instanceof z.ZodError?"INVALID_REQUEST":e.code??"INTERNAL_ERROR",message:e.message.replaceAll(root,"$ROOT")}};
      }
      if(unchanged && old!==json(await tree(root))) throw new Error(method+" wrote unexpected bytes");
      steps.push({method,params,...outcome,...unchanged?{unchanged}:{}});
      return outcome;
    }
    if(name==="ordinals"){
      for(let i=0;i<7;i++) await run("observe",{id:String(i)},true);
    }else if(name.startsWith("legacy_")){
      const ack=JSON.parse(await readFile(join(import.meta.dirname,"legacy.json"),"utf8")).steps[0].params;
      await run(acknowledge,ack,name==="legacy_time"||name==="legacy_uuid");
    }else if(["bad_retained","bad_deleting","bad_binding","safety_directory"].includes(name)){
      await run("strigoi.suspend",{mutationId:"pause"},true);
    }else if(name==="bad_catalog"){
      await run("strigoi.resume",{mutationId:"resume"});
    }else if(fixes.includes(name)&&!name.endsWith("_startup")){
      await run(checkpoint,{actorSessionId:actor,mutationId:"probe",prose:"never"});
    }
    if(["active_startup","pending_startup","bad_coordination","bad_instruction","instruction_syntax","run_invalid","startup"].includes(name)){
      const quiet=mock.method(console,"error",()=>{});
      try{await run("startup",{})}finally{quiet.mock.restore()}
      if(name==="startup")await run("strigoi.resume",{mutationId:"cannot-verify"},true);
    }else if(name==="native"){
      await run(checkpoint,{actorSessionId:actor,mutationId:"cannot-prove",prose:"never published"});
      await run("strigoi.resume",{mutationId:"no-launch"},true);
    }else if(name==="observations"){
      for(const id of ["adopt","checkpoint","ambiguous","refused","bad","absent"])await run("observe",{id},true);
      const lease={controller:{controllerId:"orchestrator:resident:strigoi"},state:"active",version:7};
      await run("demand",{workers:[{lease,subjectId:"running",lifecycle:"active"},
        {lease,subjectId:"finished",lifecycle:"done",resources:{sessionId:other}},
        {lease:{...lease,state:"released"},subjectId:"old",lifecycle:"done"}]},true);
    }else if(name==="inventory"){
      await run("demand",{workers:[]},true);
      const result=await run(checkpoint,{actorSessionId:actor,mutationId:"indexed",prose:"inventory"});
      if(!("result" in result))throw new Error(json(result));
    }else if(name==="desired"){
      await run("strigoi.suspend",{mutationId:"pause"});
      await run("strigoi.suspend",{mutationId:"pause"},true);
      await run("strigoi.disable",{mutationId:"off"});
      await run("strigoi.resume",{mutationId:"resume"});
      await run("strigoi.disable",{});
    }else if(name==="torn"){
      await run("strigoi.suspend",{mutationId:"repair"});
    }else if(name==="cas"){
      await run("cas",{expected:0,id:"initial",next:configured},true);
      await run("cas",{expected:0,id:"conflict",next:configured},true);
      await run("cas",{expected:0,id:"initial",next:{...configured,desired:"suspended"}},true);
    }else if(name==="operator" || name==="agent"){
      const method=name==="agent"?"agent.strigoi.renew":"strigoi.renew";
      const p=name==="agent"?{actorSessionId:actor,reason:"window",mutationId:"r"}:{expectedIncarnation:1,mutationId:"r"};
      await run(method,p);
      await run(method,p,true);
      await run(method,{...p,reason:"other"},true);
      await run(method,{...p,mutationId:"another"},true);
    }else if(name==="continuity"){
      const p={actorSessionId:actor,prose:"Trace π\ud800",mutationId:"checkpoint",
        sources:[{revision:sha("durable π"),id:"fixture",kind:"artifact",ignored:true}]};
      await archive.capture("artifact","fixture","durable π",[other,actor,other]);
      // Capture is the first operation after the saved starting snapshot.
      steps.push({method:"capture",params:{kind:"artifact",id:"fixture",value:"durable π",ids:[other,actor,other]},result:null});
      const result=await run(checkpoint,p);
      if(!("result" in result))throw new Error(json(result));
      await run(checkpoint,p,true);
      await run(checkpoint,{...p,prose:"changed"},true);
      await run(checkpoint,{...p,mutationId:"unknown",sources:[{kind:"turn",id:"missing",revision:"0"}]},true);
      const ref=result.result as {sha256:string,coverageId:string};
      const ack={actorSessionId:actor,mutationId:"ack",coverageId:ref.coverageId,packetHash:ref.sha256,
        handledSourceIds:[(await archive.list())[0]!.coverageSourceId],account:"Verified",recovery:{version:1}};
      await run(acknowledge,{...ack,handledSourceIds:["0".repeat(64)]},true);
      await run(acknowledge,{...ack,recovery:{version:1,baseMutationId:"unknown"}},true);
      await run(acknowledge,ack);
      await run(acknowledge,ack,true);
      await run(acknowledge,{...ack,account:"changed"},true);
      await run(acknowledge,{...ack,mutationId:"ack-2",recovery:{version:1,baseMutationId:"ack"}});
      const timer=mock.method(performance,"now",()=>0);
      try{
        await run("prompt",{kind:"checkpoint"});
        await run("prompt",{kind:"adoption"});
      }finally{timer.mock.restore()}
    }else if(name==="legacy"){
      const packet=(await repository.read()).latestPacket!;
      const first=await packets.read(packet);
      const second=await packets.read(packet,first.nextCursor);
      await run(acknowledge,{actorSessionId:actor,mutationId:"adopt-v1",coverageId:packet.coverageId,packetHash:packet.sha256,
        handledSourceIds:[second.sources[0]!.coverageSourceId],account:"Read page two"});
    }else if(name==="cutover"){
      const packet={artifactId:uuid(65),sha256:"a".repeat(64),coverageId:uuid(66)};
      const next={...active,revision:2,incarnation:2,activeGeneration:4,activeBinding:{...active.activeBinding!,sessionId:other,
        grant:{...active.activeBinding!.grant,subjectSessionId:other},resident:{name:"strigoi",incarnation:2}},
        retainedSessionIds:[actor,other],latestPacket:packet,transition:{id:"next",phase:"committed",reason:"renew",attempts:1,
          expectedIncarnation:1,predecessor:author,successor:{sessionId:other,incarnation:2,generation:4},packet}};
      await run("cas",{expected:1,id:"missing",next:{...next,latestPacket:undefined}},true);
      await run("cas",{expected:1,id:"bad",next:{...next,latestPacket:{...packet,coverageId:uuid(67)}}},true);
      await run("cas",{expected:1,id:"cutover",next});
      await run("cas",{expected:1,id:"cutover",next},true);
      await run("cas",{expected:2,id:"regress",next:{...configured,revision:3}},true);
      await run("strigoi.legacyRetirementInspect",{},true);
      await run(checkpoint,{actorSessionId:other,mutationId:"misplaced",prose:"never"},true);
    }else if(name==="gates"){
      const p={actorSessionId:actor,mutationId:"guarded",prose:"never"};
      await run(checkpoint,p,true);
      await run("cas",{expected:1,id:"generation",next:{...active,revision:2,activeGeneration:4}});
      await run(checkpoint,p,true);
      await run("cas",{expected:2,id:"hold",next:{...active,revision:3,
        hold:{code:"continuity-evidence-unavailable",detail:"incomplete",sourceIds:[]}}});
      await run(checkpoint,p,true);
      await run("cas",{expected:3,id:"adopt",next:{...active,revision:4,transition:{
        id:"pending",expectedIncarnation:0,reason:"start",phase:"adopting",successor:author,attempts:1}}});
      await run(checkpoint,p,true);
      await run("agent.strigoi.renew",{actorSessionId:actor,mutationId:"held",reason:"wait"},true);
      await run(acknowledge,{actorSessionId:actor,mutationId:"missing",account:"not captured",
        coverageId:uuid(89),packetHash:"a".repeat(64),handledSourceIds:[]},true);
      await run("strigoi.legacyRetirementInspect",{},true);
    }else if(name==="barriers"){
      const p={actorSessionId:actor,mutationId:"x",reason:"agent"};
      await run("agent.strigoi.renew",{...p,actorSessionId:other},true);
      await run("strigoi.renew",{expectedIncarnation:2},true);
      await run("agent.strigoi.renew",{...p,reason:" "},true);
      await run("strigoi.suspend",{mutationId:"stop"});
      await run("agent.strigoi.renew",p,true);
      await run("strigoi.resume",{mutationId:"start"});
      await run("agent.strigoi.renew",p,true);
    }else if(name==="safety"){
      await run("retain",{ids:[actor,actor]});
      await run("delete",{});
      await run("retain",{ids:[other]},true);
    }else if(name==="invalid"){
      await run("strigoi.legacyRetirementInspect",{},true);
      await run("strigoi.resume",{},true);
      await run("strigoi.disable",{},true);
      await run("strigoi.renew",{expectedIncarnation:1},true);
      await run("strigoi.renew",{expectedIncarnation:0,mutationId:"",bad:true},true);
      await run("strigoi.renew",{expectedIncarnation:1.5},true);
      await run("strigoi.renew",{expectedIncarnation:2**53},true);
      await run("strigoi.renew",{expectedIncarnation:-(2**53)},true);
      await run("strigoi.legacyRetirementInspect",{ignored:1},true);
      await run("strigoi.suspend",{unknown:"key"},true);
      await run("agent.strigoi.renew",{actorSessionId:actor,reason:"ok",mutationId:"x"},true);
      await run(checkpoint,{sources:[{part:-1,copy:{extra:1}}]},true);
      const oversized={actorSessionId:actor,prose:"test",mutationId:"probe",sources:Array(65).fill(null)};
      await run(checkpoint,oversized,true);
      await run(checkpoint,{...oversized,mutationId:""},true);
      await run(acknowledge,{coverageId:"?",account:" ",handledSourceIds:["x","x"],recovery:{version:2}},true);
    }else if(name==="resume"){
      await run("strigoi.resume",{mutationId:"revive"});
    }
    const after=await tree(root);
    if(name==="bad_coordination"){
      // The detail includes the absolute path. Re-key the oracle row for its portable root token.
      const rows=after[records]!.body!.trimEnd().split("\n").map(row=>JSON.parse(row));
      const last=rows.at(-1);
      const key=(next:unknown)=>sha(json({expected:last.revision-1,next}));
      if(key(JSON.parse(json(last.state).replaceAll("$ROOT",root)))!==last.requestHash)throw new Error("hold hash");
      last.requestHash=key(last.state);
      after[records]!.body=rows.map(line).join("");
    }
    await writeFile(join(import.meta.dirname,name+".json"),line({before,steps,after}));
    console.log(name,steps.map((s:any)=>s.error?.code??"ok").join(" "),Object.keys(after).length);
  }finally{await rm(root,{recursive:true,force:true})}
}
try{
  await scenario("invalid");
  for(const name of ["desired","cas","torn"])await scenario(name,configured);
  for(const name of ["operator","agent","continuity","legacy","cutover","barriers"])await scenario(name,active);
  for(const name of fixes)await scenario(name,active);
  await scenario("resume",{...active,desired:"enabled",hold:{code:"retry",detail:"unavailable",sourceIds:[]},
    transition:{id:"episode",expectedIncarnation:1,phase:"launching",reason:"test",attempts:2,recoveryAttempts:2,
      predecessor:{sessionId:actor,generation:3,incarnation:1},nextAttemptAt:at,launchStartedAt:at}});
  await scenario("safety");
  await scenario("inventory",active);
  await scenario("observations",active);
  await scenario("native",active);
  await scenario("startup",configured);
  await scenario("gates",{...active,activeBinding:{...active.activeBinding!,
    grant:{...active.activeBinding!.grant,capabilities:["thread.read"]}}});
  for(const [name,input] of Object.entries({attention:OrchestratorAttentionSchema,adoption:StrigoiAdoptionSchema})){
    const schema=JSON.stringify(z.toJSONSchema(input,{io:"input"}),function(k,v){
      if(k==="$schema"||k==="pattern"&&["date-time","uuid"].includes(this.format))return;
      return v;
    });
    await writeFile(join(import.meta.dirname,"../../../src/store/strigoi/"+name+".json"),schema+"\n");
  }
}finally{
  mock.timers.reset();
  crypto.randomUUID=original;
  syncBuiltinESMExports();
}
