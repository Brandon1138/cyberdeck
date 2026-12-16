// From repo root: node --import tsx native/broker/tests/oracles/rt-observe/generate.ts
import { appendFile, mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { ContainerNativeSource } from "../../../../../src/runtime/activity/container-native-source.js";
import { ExecutionTranscriptStore } from "../../../../../src/persistence/execution-transcript-store.js";
import { AgentActivityStore } from "../../../../../src/persistence/agent-activity-store.js";
import { TurnNativeCapture } from "../../../../../src/runtime/activity/turn-native-capture.js";
import { claudeActivity } from "../../../../../src/runtime/activity/claude-activity.js";
import { codexActivity } from "../../../../../src/runtime/activity/codex-activity.js";
import { isClaudeClearFrame } from "../../../../../src/runtime/claude-clear-frame.js";
import { observedModelParser } from "../../../../../src/runtime/observed-model.js";
import { parseCodexBudgetTelemetryLine } from "../../../../../src/runtime/provider-budget-telemetry.js";
import { conversationPreview, lineNoiseReason, stripMarkdown } from "../../../../../src/runtime/conversation-preview.js";
import { ReplayDigest } from "../../../../../src/runtime/replay-digest.js";
import { frameComposerState, frameInputReady } from "../../../../../src/runtime/composer-state.js";
import { detectProviderLimitTerminationInTail, detectSessionFatalErrorInTail } from "../../../../../src/runtime/session-liveness.js";
import { CodexScreenProgress } from "../../../../../src/runtime/codex-progress.js";
import { WorkerTurnObservationAdapter } from "../../../../../src/runtime/worker-turn-observation-adapter.js";
import { threadIdentity } from "../../../../../src/client/fleet/model-labels.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import type { ThreadEvent, ThreadReadResult } from "../../../../../src/domain/thread.js";
import type { InstructionRecord } from "../../../../../src/domain/instruction.js";

const dir = import.meta.dirname;
const id = "10000000-0000-4000-8000-000000000001";
const executionId = "20000000-0000-4000-8000-000000000002";
const native = "30000000-0000-4000-8000-000000000003";
const instruction = "40000000-0000-4000-8000-000000000004";
const at = (i: number) => new Date(Date.UTC(2026, 11, 16, 0, 0, i)).toISOString();
const clear = "<command-name>/clear</command-name>";
const codex = (i: number, type: string, payload: object) => ({ type, timestamp: at(i), payload });
const event = (i: number, type: string, turn_id: string, extra = {}) => codex(i,"event_msg",{type,turn_id,...extra});
const assistant = (i: number, id: string, content: object[]) => ({type:"assistant", timestamp:at(i), uuid:"frame-"+id,
  effort:"max",message:{role:"assistant",model:" claude-opus ",id,stop_reason:"end_turn",content}});
const stop = (i: number) => ({type:"system", subtype:"turn_duration", timestamp:at(i), uuid:"stop-"+i});
const samples = {
  claude: [
    [{type:"user",timestamp:at(0),message:{role:"user",content:"work"}},
     assistant(1,"candidate",[{type:"text",text:"Tentative."}]),
     { ...assistant(2,"other",[{type:"text",text:"side"}]), isSidechain:true, sessionId:native },
     assistant(2,"hook",[{type:"thinking"},{type:"tool_use",id:"tool",input:{query:"PRIVATE_INPUT"}}])],
    [{type:"user",timestamp:at(3),toolUseResult:{stdout:clear},message:{role:"user",content:[{type:"tool_result",tool_use_id:"tool",content:clear}]}},
     assistant(4,"after-hook",[{type:"text",text:"Actual final. 🦀"}]),stop(5)],
    [stop(7),assistant(6,"empty",[{type:"tool_use",id:"unpaired"}]),stop(7)]],
  codex: [
    [codex(0,"session_meta",{id:native,originator:"codex-tui",cwd:"/workspace"}),
     codex(0,"response_item",{type:"message",role:"developer",content:[{type:"input_text",text:"Developer context"}]}),
     codex(1,"turn_context",{model:" codex-mini ",effort:"high",turn_id:"one"}), event(1,"task_started","one"),
     codex(2,"response_item",{type:"function_call",call_id:"a",turn_id:"one",arguments:"PRIVATE_INPUT"})],
    [codex(3,"response_item",{type:"function_call_output",call_id:"a",turn_id:"one"}),
     codex(3,"response_item",{type:"message",role:"assistant",content:[{type:"output_text",text:"In progress."}]}),
     codex(3,"event_msg",{type:"token_count",info:{total_token_usage:{input_tokens:25,output_tokens:5}},
       rate_limits:{primary:{used_percent:12},secondary:{used_percent:26.5}}}),
     event(4,"task_complete","one",{last_agent_message:null})],
    [event(5,"task_started","two"), event(6,"task_complete","one"), event(7,"turn_aborted","two"),
     event(7,"task_complete","three",{last_agent_message:"Tied timestamp."}),
     event(8,"task_started","four"),event(7,"task_complete","three")]],
};

async function generate(provider: "claude"|"codex") {
  const root=await mkdtemp(join(tmpdir(),"observe-oracle-"));
  const session={id,provider,executor:"orbstack-container",generation:2,execution:{
    executor:"orbstack-container",sessionId:id,workerId:id,generation:2,executionId}} as SessionRecord;
  try {
    const source=new ContainerNativeSource(join(root,"containers"));
    const relative=provider==="codex"?".codex/sessions/2026/12/16/rollout.jsonl":".claude/projects/-workspace/"+id+".jsonl";
    const path=join(source.stateRoot(id),relative);
    await mkdir(dirname(path),{recursive:true});
    const store=new ExecutionTranscriptStore(root,{},source,()=>session);
    const input={sessionId:id,provider,cwd:"/workspace",createdAt:at(0),turnNumber:1,allowFallback:true};
    const recorder=await AgentActivityStore.open(join(root,"activity"));
    const cursors=join(root,"cursors");
    const record={id:instruction,targetSessionId:id,status:"submitted",expectedTurn:1} as InstructionRecord;
    const capture=()=>new TurnNativeCapture(cursors,recorder,{read:async()=>({events:[],nextCursor:0} as ThreadReadResult)},
      {list:async()=>[record]});
    const steps=[];
    for(const [i,frames] of samples[provider].entries()){
      const chunk=frames.map(f=>JSON.stringify(f)+"\n").join("");
      await appendFile(path,chunk);
      const snapshot=await source.read(session);
      const observation=await store.observeProviderTurns(input);
      steps.push({chunk,snapshot,observation});
      if(i===0) await capture().captureRunning(session,snapshot.pending!,1);
      if(i===1){
        const t=snapshot.turns[0]!;
        await capture().captureCompleted(session,{id:native,sessionId:id,kind:"turn",source:"provider",occurredAt:t.providerOccurredAt,cursor:2,data:{...t.data,semanticTurnId:provider+":"+t.providerTurnId,
          turnNumber:1,providerOccurredAt:t.providerOccurredAt}} as ThreadEvent);
      }
    }
    const binding=await readFile(source.bindingPath(id),"utf8");
    const [name]=await readdir(cursors);
    const file=join(cursors,name!);
    const raw=await readFile(file,"utf8");
    const meta=await stat(path);
    const cursor=raw.replace('"device":'+meta.dev,'"device":0').replace('"inode":'+meta.ino,'"inode":0');
    // Keep deterministic event IDs, including tool-result parents. Scrub only
    // random UUIDs and the wall clock recorded at the append boundary.
    const journal=(await readFile(join(root,"activity","activity.jsonl"),"utf8")).trimEnd().split("\n").map(line=>{
      const row=JSON.parse(line);
      if(!["provider.turn","tool.invocation"].includes(row.kind))row.eventId="<random>";
      row.observedAt="<clock>";
      return JSON.stringify(row)+"\n";
    }).join("");
    const mode=async(p:string)=>(await stat(p)).mode&0o777;
    const modes=await Promise.all([source.bindingPath(id),dirname(source.bindingPath(id)),file,cursors].map(mode));
    const fixture={session,input,relative,steps,binding,name,cursor,modes,journal};
    await writeFile(join(dir,provider+".json"),JSON.stringify(fixture).replaceAll(root,"<root>")+"\n");
    await recorder.close?.();
  } finally {await rm(root,{force:true,recursive:true});}
}

const adapter=new WorkerTurnObservationAdapter();
const surfaces=([
  ["codex","› Ask Codex to do anything\r\n100% context left"],
  ["codex","› operator draft\r\n? for shortcuts"],
  ["claude","\x1b[1P│ > unsent draft │\r\n? for shortcuts"],
  ["cursor","→ Add a follow-up       ctrl+c to stop\r\n1 task\r\nClaude Opus 5.5 300K High · 69.8% · 19 files edited      Run Everything\r\n~/project · main"],
  ["cursor","│ ▶ [a] Trust this workspace    │\r\n│   [q] Quit                    │"],
  ["antigravity","│ > Ask Gemini about this codebase │\r\n? for shortcuts"],
] as const).map(([provider,raw])=>{
  const replay=adapter.createReplay(4096);
  const digest=new ReplayDigest(4096);
  replay.appendBytes(Buffer.from(raw));
  digest.appendBytes(Buffer.from(raw));
  const activity=adapter.activity(provider,replay);
  const frame=digest.currentScreen()?.text ?? digest.frameText();
  const input=digest.inputFrameText();
  const composer=frameComposerState(provider,frame,{modalOpen:activity==="needs-input"});
  return {provider,raw,screen:digest.currentScreen()?.text,history:digest.frameText(),frame,input,
    activity,composer,ready:frameInputReady(provider,input),expected:adapter.composer(provider,replay)};
});
const faults=[{text:"API Error: 401 authentication_error",truncated:false},
  {text:"API Error: 401 authentication_error",truncated:true},{text:"API Error: 400 prompt is too long",truncated:false},
  {text:"API Error: 503",truncated:false}].map(tail=>({tail,limit:detectProviderLimitTerminationInTail(tail),
    fault:detectSessionFatalErrorInTail(tail),expected:adapter.fatalTermination(tail,at(0))}));
const truncation=[100,201,4001].map(max=>({max,expected:adapter.truncateResult("🦀".repeat(2200),max)}));
const screen=new CodexScreenProgress();
const progress=["","Running tool\n• Working (1s • esc to interrupt)\n› draft",
  "Running tool   \n◉ Working (12s • esc to interrupt)\n› changed", "unrecognized",
  "• Working (quoted esc to interrupt)\nAnswer\n• WORKING (esc to interrupt)", "• Working (esc to interrupt)"]
  .map(frame=>({frame,revision:screen.observe(frame)}));
const starting=["• Starting MCP servers (5/10): test","• Starting MCP servers (x/10):", "• Working (esc to interrupt)"].map(frame=>{
  const replay=adapter.createReplay(4096);
  replay.appendBytes(Buffer.from(frame));
  return {frame,value:adapter.starting("codex",replay)};
});
const lines=[...samples.claude.flat(),...samples.codex.flat(),
  {type:"user",message:{content:[{text:"  "+clear.slice(0,8)},{text:clear.slice(8)}]}},
  {type:"user",message:{content:" "+clear}}, {type:"user",message:{content:clear},toolUseResult:null},
  codex(4,"response_item",{type:"reasoning"}),codex(4,"response_item",{type:"future"}),
  codex(4,"response_item",{type:"custom_tool_call"}),codex(4,"response_item",{type:"custom_tool_call_output",call_id:"abc"}),
  codex(4,"event_msg",{type:"token_count",info:{rate_limits:[{usedPercent:7,windowMinutes:10080},{used_percent:3,window_minutes:300}]}}),
  codex(4,"event_msg",{type:"token_count",info:{total_token_usage:{total_tokens:0},rate_limits:{usedPercent:101}}}),
  {type:"assistant",isMeta:true,message:{model:"ignored"}}, {type:"turn_context",payload:{model:"a",effort:"nope"}}]
  .map(frame=>{
    const line=JSON.stringify(frame);
    return {line,claude:claudeActivity(frame),codex:codexActivity(frame),clear:isClaudeClearFrame(frame),rawClear:isClaudeClearFrame(line),
      claudeModel:observedModelParser("claude")!(line),codexModel:observedModelParser("codex")!(line),
      session:parseCodexBudgetTelemetryLine(line,"session"),weekly:parseCodexBudgetTelemetryLine(line,"weekly")};
  });
const previews=[];
const fixtures=join(process.cwd(),"tests","fixtures","preview");
for(const name of ["worker-wait-specimen.txt","codex-pane.txt","claude-opus-pane.txt"]){
  const replay=await readFile(join(fixtures,name),"utf8");
  previews.push({name,expected:conversationPreview({replay})});
}
for(const input of [{},{replay:"❯ Rebuild the header\n* Levitating… (2m 10s)"},{replay:"❯ 1. Yes\n 2. No\nEsc to cancel"},
  {replay:"\x1b]0;title\x07> Ask me\r\n\x1b[32mThe reply is ready.\x1b[0m"},
  {replay:"view. Some are already merged into main."},{storedPreview:"Ran 1 shell command",prompt:"A **task**"},
  {transcript:[{role:"assistant" as const,text:"A reply with **bold** and [links](url)."}],maxLength:14},
  {storedPreview:"🦀 🦀 🦀 tests",maxLength:5},{storedPreview:"**Heading**\n~~~\nhidden\n~~~\nThe test finished."},
  {replay:"Working\n\nShort reply"},{transcript:[{role:"user" as const,text:"What next?"}]}]){
  previews.push({input,expected:conversationPreview(input)});
}
const markdown=["## **Bold** heading","- See [the docs](https://example.com) for "+String.fromCharCode(96)+"--flag"+String.fromCharCode(96),
 "> quoted _emphasis_ and ~~strike~~","1. ![message](url) <b>reply</b> | __done__","snake_case_name"].map(s=>[s,stripMarkdown(s)]);
const noise=["Ran 1 shell command","Running 1 shell command…","Read 4 files","⏺ Bash(test)","⎿  Test Files  38 passed",
  "▲ 3 MCP servers need authentication · run /mcp","Tip: Try the Desktop app.","https://chatgpt.com/codex",
  "model: gpt-x high","■ Conversation interrupted","Do you want to proceed?","❯ 1. Yes","2. Yes, and don't ask again",
  "Claude needs your permission to use Bash","Do you trust the contents of this project?","? for shortcuts","› Merge the changes",
  "1. Yes, it works.","Ran 3 tests and they all pass.","The reply mentions 47.3k tokens of context.",
  "* Levitating… (14m 25s · ↓ 47.3k tokens)","✳ Puttering…","ontificating…","* Cogitating for 11m 12s","─ Worked for 12m 25s ─",
  "(2s · thinking with high effort)","✢ n f thinking with high effort","esc to interrupt","↓ 25 tokens · thinking with high effort)","12% context left"]
  .map(s=>[s,lineNoiseReason(s,true)]);
const fallback=[];
const root=await mkdtemp(join(tmpdir(),"observe-fallback-"));
try {
  const store=new ExecutionTranscriptStore(root,{now:()=>at(0)},new ContainerNativeSource(join(root,"containers")),()=>undefined);
  for(const provider of ["cursor","antigravity"]){
    const input={sessionId:id,provider,cwd:"/workspace",createdAt:at(0),turnNumber:1,fallbackText:"Terminal reply."};
    const model = observedModelParser(provider)?.(JSON.stringify({type:"turn_context",payload:{model:"fake"}}));
    const label=threadIdentity({id,provider,model:"launch-model",...(model?{observedModel:model}:{})} as SessionRecord);
    fallback.push({input,label,expected:await store.observeProviderTurns(input)});
  }
} finally {await rm(root,{force:true,recursive:true});}
await writeFile(join(dir,"pure.json"),JSON.stringify({progress,starting,lines,previews,markdown,noise,fallback,surfaces,faults,truncation})+"\n");
await generate("claude");
await generate("codex");
