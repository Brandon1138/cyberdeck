import { mkdtemp, readdir, readFile, realpath, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ArtifactStore } from "../../../../../src/persistence/artifact-store.js";
import { LeaseStore } from "../../../../../src/persistence/lease-store.js";
import { WorktreeLeaseManager } from "../../../../../src/control-plane/worktree-lease-manager.js";
import { DispatchRequestSchema } from "../../../../../src/domain/dispatch.js";
import { AppServerJobDispatchAdapter, type AppServerProcessHandle } from "../../../../../src/app-server/dispatch-adapter.js";
import { defaultApplyWorkerMode, defaultJobLaunchEnvironment } from "../../../../../src/app-server/dispatch-defaults.js";
import { AppServerJsonDecoder } from "../../../../../src/app-server/protocol.js";

export async function appServer(){
  const input={schemaVersion:1,jobId:"11111111-1111-4111-8111-111111111111",correlationId:"22222222-2222-4222-8222-222222222222",
    request:{schemaVersion:1,provider:"codex",cwd:"/trees/仓库",sandbox:"workspace-write" as const,model:"fixture",instruction:"inspect\n\"tree\""}};
  const source={PATH:"/test",CODEX_HOME:"/test/home",OPENAI_BASE_URL:"fixture",TERM:"term",UNLISTED:"drop",TMUX:"drop"};
  const replies=[
    {id:1,result:{userAgent:"codex-cli 0.144.6",codexHome:"/test/home",platformFamily:"unix",platformOs:"macos"}},
    {id:2,result:{cwd:input.request.cwd,model:"fixture",approvalPolicy:"on-request",approvalsReviewer:"user",sandbox:{type:"workspaceWrite"},thread:{id:"thread-1"}}},
    {id:3,result:{turn:{id:"turn-1"}}},
  ];
  const events=[
    {method:"turn/started"},
    {id:99,result:{}},
    {method:"item/completed",params:{item:{type:"agentMessage",text:"A😀"}}},
    {method:"item/completed",params:{item:{type:"agentMessage",text:"B"}}},
    {method:"thread/tokenUsage/updated",params:{tokenUsage:{last:{inputTokens:3,outputTokens:0,totalTokens:3}}}},
    {method:"turn/completed",params:{turn:{id:"other",status:"completed"}}},
    {method:"turn/completed",params:{turn:{id:"turn-1",status:"completed"}}},
  ];
  const writes:string[]=[];
  let command:unknown,stdout!:(chunk:Buffer)=>void;
  const process:AppServerProcessHandle={
    onStdout(l){stdout=l},onStderr(){},onError(){},onExit(){},endStdin(){},kill(){},
    write(data){writes.push(data);const reply=replies.find(r=>r.id===JSON.parse(data).id);
      if(reply)queueMicrotask(()=>stdout(Buffer.from(JSON.stringify(reply)+"\n")))},
  };
  const now="2026-07-21T12:00:00.000Z";
  const adapter=new AppServerJobDispatchAdapter({sourceEnvironment:source,spawn:cmd=>{command=cmd;return process},now:()=>now});
  const progress:unknown[]=[];
  const report=new Promise(resolve=>adapter.onReport(resolve));
  adapter.onProgress(p=>progress.push(p));
  const accepted=await adapter.dispatch(DispatchRequestSchema.parse(input));
  stdout(Buffer.from(events.map(e=>JSON.stringify(e)+"\n").join("")));
  const errors=["not-json\n","[]\n",'{"jsonrpc":"1.0"}\n',"{"].map(raw=>{
    const decoder=new AppServerJsonDecoder();
    try{decoder.push(Buffer.from(raw));decoder.flush()}catch(e){const {code,message}=e as {code:string,message:string};return {raw,code,message}}
  });
  const allKeys=new Proxy({}, {get:(_,key)=>String(key)});
  const environment=defaultJobLaunchEnvironment(allKeys,"codex",input.request,{platform:"linux"});
  const caveman=defaultApplyWorkerMode("test","caveman",{CYBERDECK_CAVEMAN_SKILL:"/dev/null"});
  const result={input,source,now,command,writes:[...writes],replies,events,accepted,progress,report:await report,errors,environment,caveman};
  const root=await realpath(await mkdtemp(join(tmpdir(),"edges-")));
  try {
    let n=100;
    const sources={now:()=>now,idFactory:()=>"10000000-0000-4000-8000-"+String(n++).padStart(12,"0")};
    const durable=new AppServerJobDispatchAdapter({now:sources.now,spawn:()=>process,sourceEnvironment:source,
      leaseManager:new WorktreeLeaseManager({store:new LeaseStore(root,sources),...sources}),
      artifactStore:new ArtifactStore(root,sources)});
    const durableReport=new Promise(resolve=>durable.onReport(resolve));
    const thread=replies.find(r=>r.id===2)!;
    Object.assign(thread.result,{cwd:root});
    await durable.dispatch(DispatchRequestSchema.parse({...input,request:{...input.request,cwd:root}}));
    Object.assign(thread.result,{cwd:input.request.cwd});
    stdout(Buffer.from(events.map(e=>JSON.stringify(e)+"\n").join("")));
    const terminal=await durableReport;
    const files=[];
    for(const path of (await readdir(root,{recursive:true})).sort()){
      const info=await stat(join(root,path));
      files.push({path,mode:info.mode&0o777,...(info.isFile()?{body:await readFile(join(root,path),"utf8")}:{})});
    }
    const disk=JSON.parse(JSON.stringify({terminal,files}).replaceAll(root,"/fixture"));
    return {...result,disk};
  }finally{await rm(root,{recursive:true,force:true})}
}
