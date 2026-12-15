// Isolated mutations of the existing seeds. Run via generate.ts.
import { createHash } from "node:crypto";
import { mkdir, readFile, rename, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";

export const fixes = [
  "legacy_time", "legacy_alias", "legacy_link", "legacy_uuid",
  "run_time", "run_leap", "run_invalid", "bad_retained", "bad_deleting",
  "bad_archive", "bad_coordination", "bad_instruction", "instruction_syntax", "changed_instruction",
  "bad_binding", "bad_catalog", "source_directory", "safety_directory",
  "source_loop", "active_startup", "pending_startup", "ordinals",
];
const digest = (v: unknown) => createHash("sha256").update(JSON.stringify(v)).digest("hex");
const upper = "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF";

export async function mutate(root: string, name: string, actor: string, at: string, uuid: (n:number)=>string) {
  const write = (file:string, ...rows: unknown[]) => writeFile(join(root,file),
    rows.map(row=>JSON.stringify(row)+"\n").join(""),{mode:0o600});
  const dir="orchestration/strigoi/";
  if(name.startsWith("legacy_")){
    const file="artifacts/metadata/"+uuid(105)+".json";
    const meta=JSON.parse(await readFile(join(root,file),"utf8"));
    const d=meta.descriptor;
    if(name==="legacy_time") d.createdAt=at.replace("T","t");
    if(name==="legacy_uuid") d.producedByJobId=upper;
    if(name==="legacy_alias") d.content.path=d.content.path.replace("/sha256/","/metadata/../sha256/");
    if(name==="legacy_link"){
      await rename(d.content.path,d.content.path+".copy");
      await symlink(d.content.path.split("/").at(-1)+".copy",d.content.path);
    }
    await write(file,meta);
  }
  if(name.startsWith("run_")){
    const time=name==="run_time"?at.replace("T","t"):name==="run_leap"?"2026-12-31T23:59:60Z":"invalid";
    await write("orchestration/workflow-runs.jsonl",{id:uuid(13),ownerSessionId:actor,name:"plan",
      participantSessionIds:[actor],status:"active",limits:{},messageCount:1,turnCount:1,createdAt:time,updatedAt:time});
  }
  if(name==="bad_retained"||name==="bad_deleting"){
    const state={schemaVersion:1,retainedSessionIds:name==="bad_retained"?[upper]:[],
      deletions:name==="bad_deleting"?[{sessionId:upper,phase:"pending"}]:[]};
    await write(dir+"evidence-safety.json",{state,sha256:digest(state)});
  }
  if(name==="pending_startup"){
    const state={schemaVersion:1,retainedSessionIds:[],deletions:[{sessionId:uuid(2),phase:"pending"}]};
    await write(dir+"evidence-safety.json",{state,sha256:digest(state)});
  }
  if(name==="bad_archive"){
    const sources=[{kind:"turn",id:"a",revision:"0",sha256:"a".repeat(64),coverageSourceId:"b".repeat(64),
      copy:{artifactId:uuid(32),sha256:"a".repeat(64)},sessionIds:[upper],part:0}];
    await write(dir+"sources.json",{schemaVersion:1,sources,sha256:digest(sources)});
    await writeFile(join(root,dir+"sources.json.initialized"),"1\n",{mode:0o600});
  }
  if(name==="bad_coordination")
    await writeFile(join(root,"orchestration/worker-coordination-v1.jsonl"),"broken\n",{mode:0o600});
  if(name==="instruction_syntax") await writeFile(join(root,"orchestration/instructions.jsonl"),"broken\n",{mode:0o600});
  if(name==="bad_instruction") await write("orchestration/instructions.jsonl",{});
  if(name==="changed_instruction"){
    const row={id:uuid(11),actorSessionId:actor,targetSessionId:uuid(2),message:"read",
      status:"queued",createdAt:at,updatedAt:at,messageId:uuid(12),hop:0};
    await write("orchestration/instructions.jsonl",row,{...row,message:"changed"});
  }
  if(name==="bad_binding") await write("orchestration/bindings.jsonl",{});
  if(name==="bad_catalog") await write("sessions/catalog.jsonl",{});
  if(name==="source_directory") await mkdir(join(root,dir+"sources.json.initialized"),{mode:0o700});
  if(name==="safety_directory") await mkdir(join(root,dir+"evidence-safety.json.initialized"),{mode:0o700});
  if(name==="source_loop") await symlink("sources.json.initialized",join(root,dir+"sources.json.initialized"));
  if(name==="ordinals"){
    await mkdir(join(root,"threads"),{mode:0o700});
    const rows = [[1,1],[[1],[1]],[{n:1},{n:1}],[null,null],[undefined,undefined],
      [undefined,null],[null,undefined]].flatMap(([expected,actual],i)=>{
      const event={sessionId:actor,occurredAt:at};
      return [{...event,id:uuid(800+i*2),cursor:i*2+1,source:"broker",kind:"instruction",text:"checkpoint",
        data:{generation:3,instructionId:String(i),instructionState:"rendered",successionKind:"checkpoint",expectedTurn:expected}},
        {...event,id:uuid(801+i*2),cursor:i*2+2,source:"provider",kind:"turn",text:JSON.stringify({checkpoint:String(i)}),
          data:{turnNumber:actual,transport:"provider-native"}}];
    });
    await write("threads/semantic-transcript.jsonl",...rows);
  }
}
