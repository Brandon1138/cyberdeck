// Run from the repository root with node --import tsx. Never load a provider CLI.
// Every path belongs to the throwaway root. Replace the variable prefix before recording.
import { chmod, lstat, mkdir, mkdtemp, readFile, readdir, readlink, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { CodexProviderAdapter } from "../../../../../src/providers/codex.js";
import { CodexOrchestratorHome } from "../../../../../src/providers/codex/orchestrator-home.js";
import { CodexWorkspaceTrust } from "../../../../../src/providers/codex/workspace-trust.js";
import { CodexRemoteBootstrap } from "../../../../../src/providers/codex/remote-bootstrap.js";
import { bindCodexThreadMcp } from "../../../../../src/providers/codex/remote-mcp-bridge.js";
import { readCodexDeveloperInstructions } from "../../../../../src/providers/codex/effective-instructions.js";
import { CursorProviderAdapter } from "../../../../../src/providers/cursor/session-adapter.js";
import { buildCursorHeadlessCommand } from "../../../../../src/providers/cursor/commands.js";
import { CursorStreamDecoder } from "../../../../../src/providers/cursor/stream-codec.js";
import { captureScoutWorkspaceStateHash } from "../../../../../src/providers/cursor/workspace-state.js";
import { AntigravityProviderAdapter } from "../../../../../src/providers/antigravity/session-adapter.js";
import { buildAntigravityHeadlessCommand } from "../../../../../src/providers/antigravity/commands.js";
import { ANTIGRAVITY_CAPABILITIES } from "../../../../../src/providers/antigravity/capabilities.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import type { JobRequest } from "../../../../../src/domain/job.js";
import { dispatchCases } from "./reports.js";

const root = await realpath(await mkdtemp(join(tmpdir(), "provider-b-")));
const output = new URL("golden.jsonl", import.meta.url);
const rows: string[] = [];
const source = { HOME: join(root,"home"), PATH:"/usr/bin:/bin", USER:"fixture", LANG:"C", TERM:"screen",
  PWD:"/wrong", SSH_AUTH_SOCK:"/denied", CYBERDECK_PROCESS_ROLE:"bad", PROVIDER_TOKEN:"dropped",
  CURSOR_CONFIG_DIR:"global", CODEX_HOME:join(root,"codex"), OPENAI_BASE_URL:"https://unused.invalid",
  NO_PROXY:"localhost", NODE_EXTRA_CA_CERTS:"/fixture.pem" };
const cwd = join(root,'work "A"');
const mcp = {nodePath:"/Node's bin/node",cliPath:"/install folder/dist/cli.js"};
const directory = join(root,"launch");
const stateDirectory=join(root,"state 'quoted'");
const id="11111111-1111-4111-8111-111111111111";
const prompt="Check this\n✓";
const base = {id, cwd, kind:"orchestrator", sandbox:"workspace-write", approvalMode:"auto", model:"fixture"};
const record = (name:string, body:object) => rows.push(JSON.stringify({name,...body}).replaceAll(root,"@ROOT@"));
const capture = (fn:()=>unknown) => {
  try {return fn()} catch (error) {
    const e=error as Error & {code?:string}; return {code:e.code,message:e.message};
  }
};
async function tree(name:string, path:string){
  const files:Record<string,unknown>={};
  async function visit(rel:string){
    const p=join(path,rel), s=await lstat(p), mode=s.mode & 0o777;
    if(s.isSymbolicLink()) files[rel]={link:await readlink(p)};
    else if(s.isFile()) files[rel]={mode,body:await readFile(p,"utf8")};
    else {
      files[rel]={mode};
      for(const entry of (await readdir(p)).sort()) await visit(join(rel,entry));
    }
  }
  await visit(".");
  record(name,{files});
}
async function seed(path:string,body:string,mode=0o600){
  await mkdir(join(path,".."),{recursive:true,mode:0o700});
  await writeFile(path,body,{mode}); await chmod(path,mode);
}
async function main(){
  await mkdir(cwd);
  record("inputs",{source,cwd,mcp,directory,stateDirectory,id,prompt});
  const config=[
    'model_provider = "headroom"', 'openai_base_url = "http://localhost:8787/v1"', 'model = "test"',
    'array = [ "a", "b", 7, { v = true } ]','when = 2026-03-02T03:04:05Z','[plugins."headroom@market"]','enabled=true',
    '[plugins."other@market"]','enabled=true','[model_providers.openai]','base_url="ignore"',
    '[model_providers.custom]','name="ok"','[mcp_servers.tool]','command="tool"','args=["--arg", "ø"]',
    '[features]', 'memories=true','hooks=true', '[projects."/worker"]','trust_level="untrusted"',
    '[hooks.state."source-hook"]','trusted=false','[[items]]','id="one"','[[items]]','id="two"',''
  ].join("\n");
  const hooks=JSON.stringify({hooks:{SessionStart:[{matcher:"*",hooks:[
    {type:"command",command:"/bin/HEADROOM init"},{command:"headroom_worker"}, {command:"myheadroom"},
    {command:"keep custom",meta:1e-7,text:"\ud800"}]},{hooks:[{command:"headroom-run"}]}],Stop:[]}});
  const home=new CodexOrchestratorHome(source.CODEX_HOME);
  record("settings",{config,hooks});
  await seed(join(source.CODEX_HOME,"auth.json"),'{"fixture":true}');
  await seed(join(source.CODEX_HOME,"AGENTS.md"),"instructions");
  await seed(join(source.CODEX_HOME,"installation_id"),"private");
  await seed(join(source.CODEX_HOME,"config.toml"),config);
  await seed(join(source.CODEX_HOME,"hooks.json"),hooks);
  await mkdir(home.directory);
  for(const name of ["config.toml","hooks.json"]) await symlink(join(source.CODEX_HOME,name),join(home.directory,name));
  await home.prepare();
  await tree("managed",source.CODEX_HOME);
  const added='\n[projects."/dedicated"]\ntrust_level="trusted"\n[hooks.state."local-hook"]\ntrusted=true\n';
  const changed='model="new"\n[features]\nhooks=true\n[projects."/worker"]\ntrust_level="trusted"\n';
  record("refreshInputs",{added,changed});
  const managed=join(home.directory,"config.toml");
  await writeFile(managed,await readFile(managed,"utf8")+added);
  await writeFile(join(source.CODEX_HOME,"config.toml"),changed);
  await Promise.all([home.prepare(),home.prepare()]);
  await tree("refreshed",source.CODEX_HOME);

  const configPath=join(root,"trust/config.toml"),settingsPath=join(root,"trust/settings.json");
  const initial='model = "unchanged"';
  const settings='{"other":1.0,"nested":[{"2":1,"1":2,"empty":[],"utf":"\\ud800"}],"trustedWorkspaces":["/prior"]}';
  record("trustInputs",{initial,settings});
  await seed(configPath,initial);
  await seed(settingsPath,settings);
  const trust=new CodexWorkspaceTrust({configPath});
  const agy=new AntigravityProviderAdapter({sourceEnvironment:source,settingsPath});
  const session={...base,provider:"antigravity",sandbox:"read-only",approvalMode:"prompt",kind:"worker",effort:"high"} as SessionRecord;
  await Promise.all([trust.trust(cwd),trust.trust(cwd),agy.prepareLaunch(session),agy.prepareLaunch(session)]);
  await tree("trust",join(root,"trust"));
  const guest='/guest/repo\t"quoted"\\child';
  const guestPath=join(root,"guest/.codex/config.toml");
  await new CodexWorkspaceTrust({configPath:guestPath,canonicalize:async p=>p}).trust(guest);
  record("guest",{guest,body:await readFile(guestPath,"utf8"),mode:(await lstat(guestPath)).mode&0o777});
  for (const [index,s] of [session,{...session,approvalMode:"auto"},{...session,sandbox:"workspace-write"},
    {...session,model:"some-Fable-thing"},{...session,model:"--agent"},{...session,effort:"ultra"}].entries()){
    record("agy"+index,{session:s,plan:capture(()=>agy.buildLaunchSpec(s as SessionRecord,prompt))});
  }
  record("agyMore",{capabilities:ANTIGRAVITY_CAPABILITIES,submit:agy.submitInput(prompt).toString(),
    resume:capture(()=>agy.buildResumeSpec(session))});
  const chat={...base,provider:"cursor",workspace:{worktreePath:cwd,writableRoots:["/z",cwd,"/d/../a","/z"]},
    providerInstructions:"instructions"} as unknown as SessionRecord;
  const cursor=new CursorProviderAdapter({sourceEnvironment:source,directory,stateDirectory,mcp});
  const scoutBox=join(root,"scout");
  const scout={...base,provider:"cursor",kind:"worker",sandbox:"read-only",profile:"scout",
    scout:{dropBoxPath:scoutBox,reportPath:join(scoutBox,"report.json")}} as SessionRecord;
  for(const [index,s] of [chat,{...chat,kind:"worker",workerMode:"caveman"}, {...chat,sandbox:"read-only"},
    {...chat,effort:"medium"}, {...chat,sandbox:"read-only",workspace:undefined,kind:undefined,providerInstructions:undefined},
    scout].entries()){
    const item=s as SessionRecord;
    record("cursor"+index,{session:s,plan:capture(()=>cursor.buildLaunchSpec(item,prompt)),
      defer:cursor.deferInitialPrompt(item),resume:capture(()=>cursor.buildResumeSpec(item)),
      bound:capture(()=>cursor.buildResumeSpec({...item,launchRecord:{args:[id]}} as SessionRecord))});
  }
  await cursor.prepareLaunch(chat,cursor.buildLaunchSpec(chat));
  await tree("host",directory);
  await cursor.prepareLaunch({...chat,kind:"worker"},cursor.buildLaunchSpec(chat));
  await tree("worker",directory);
  const fake=join(root,"mock-scout");
  const mock='#!/bin/sh\nset -eu\n[ "$*" = "mcp disable __cyberdeck_scout_isolation__" ]\np="$CURSOR_DATA_DIR/projects/fixture"\nmkdir -p "$p"\nprintf "[]" >"$p/mcp-disabled.json"\n';
  const user='{"mcpServers":{"🧪":{},"common":{}}}',project='{"mcpServers":{"\\ue000":{},"common":{},"other":{}}}';
  record("isolationInputs",{mock,user,project});
  await seed(join(source.HOME,".cursor/mcp.json"),user);
  await seed(join(cwd,".cursor/mcp.json"),project);
  await seed(fake,mock,0o700);
  await cursor.prepareLaunch(scout,{...cursor.buildLaunchSpec(scout,prompt),executable:fake});
  await tree("isolated",scoutBox);
  for (const frames of [
    ["Starting","\n→ \n","\n→ \n","\n/run-everything: currently enabled"],
    ["→ Plan, search, build anything","\n/run-everything (currently disabled)","\n→ \n","\n/run-everything currently enabled"],
    ["Add a follow-up","\n/run-everything currently enabled","\n→ \n","\n/run-everything currently disabled"]
  ]){
    const script=[...frames],events:(number|string)[]=[];
    let text=script.shift()!;
    const failure=await cursor.initializeSession(chat,{snapshot:()=>Buffer.from(text),write:b=>events.push(b.toString()),
      wait:async ms=>{events.push(ms);text+=script.shift()??""}}).catch(e=>({code:e.code,message:e.message}));
    record("input",{frames,events,failure});
  }
  for(const provider of ["cursor","antigravity"]){
    const job={provider,cwd,sandbox:"read-only",model:"m",instruction:prompt} as JobRequest;
    record("job"+provider,{job,plan:provider==="cursor"?buildCursorHeadlessCommand(job,{sourceEnvironment:source,streamPartialOutput:true})
      :buildAntigravityHeadlessCommand(job,{sourceEnvironment:source})});
  }
  const bytes='{"s":"🧪"}\r\n\nnot-json\n{"v":4}\n{"last":';
  const decoder=new CursorStreamDecoder();
  record("codec",{bytes,frames:[...decoder.push(Buffer.from(bytes)),...decoder.flush()]});
  const codex=new CodexProviderAdapter({sourceEnvironment:source,mcp,orchestratorHome:{directory:home.directory,prepare:async()=>{}},
    runCommand:async()=>'{"status":"connected"}',resolveDeveloperInstructions:async()=>"inherited"});
  for(const kind of ["worker","orchestrator"]){
    const s={...base,provider:"codex",kind,effort:"xhigh"} as SessionRecord;
    const spec=codex.buildLaunchSpec(s,prompt);
    const original=structuredClone(spec);
    await codex.prepareLaunch(s,spec);
    if(kind==="orchestrator"){
      if(spec.args[1]!==createRequire(import.meta.url).resolve("tsx")||!spec.args[2]?.endsWith("remote-mcp-launch.ts"))throw Error("launcher");
      spec.args.splice(0,3,"--import","/fixture/tsx","/fixture/remote-mcp-launch.ts");
    }
    record("codex"+kind,{original,prepared:spec,submit:codex.submitInput(prompt).toString()});
  }
  const configReader='read -r line; printf "%s\\n" "$line" >reader; echo \'{"id":1,"result":{}}\'; read -r line; printf "%s\\n" "$line" >>reader; read -r line; printf "%s\\n" "$line" >>reader; echo \'{"id":2,"result":{"config":{"developer_instructions":"native"}}}\'; read -r line';
  const result=await readCodexDeveloperInstructions({cwd,env:source},{executable:"/bin/sh",args:["-c",configReader]});
  record("reader",{configReader,result,requests:await readFile(join(cwd,"reader"),"utf8")});
  for(const method of ["thread/start","thread/resume","thread/fork","turn/start"]){
    const data=JSON.stringify({id:9,method,params:{cwd,model:"m",config:{"features.hooks":true,other:"value"}}});
    const bound=bindCodexThreadMcp(Buffer.from(data),{sessionId:id,homeDirectory:home.directory,mcp},"inherited");
    record("bind",{data,bound:bound.toString()});
  }
  const bootstrap=new CodexRemoteBootstrap(home.directory,id);
  await bootstrap.outgoing(JSON.stringify({id:9,method:"thread/start",params:{cwd}}));
  await bootstrap.incoming(JSON.stringify({id:9,result:{thread:{id:"native",cwd,turns:[]}}}));
  const receiptPath=join(home.directory,"cyberdeck-bootstrap",id+".json");
  const receipt=await readFile(receiptPath,"utf8");
  await writeFile(receiptPath,receipt.replace(JSON.parse(receipt).createdAt,"2026-12-01T00:00:00.000Z"));
  await tree("bootstrap",join(home.directory,"cyberdeck-bootstrap"));
  // Supply a read-only Git transcript, so this test never creates or mutates a Git index.
  const git=["#!/bin/sh",'case "$*" in','*--show-toplevel*) cd "$3"; pwd -P;;','*--verify*) echo abc;;',
    '*status*) printf "?? a\\0?? z\\0";;', '*ls-files*) printf "z\\0a\\0";;', '*diff*) echo diff;;','*) exit 1;;','esac'].join("\n");
  await seed(join(root,"bin/git"),git,0o700);
  await seed(join(cwd,"a"),"bytes\n");
  await symlink("a",join(cwd,"z"));
  const old=process.env.PATH;
  try {
    process.env.PATH=join(root,"bin");
    record("fingerprint",{hash:await captureScoutWorkspaceStateHash(cwd)});
  } finally {process.env.PATH=old;}
  for(const row of await dispatchCases(cwd))record("report",row);
}
try {
  await main();
  await writeFile(fileURLToPath(output),rows.join("\n")+"\n");
} finally { await rm(root,{recursive:true,force:true}); }
