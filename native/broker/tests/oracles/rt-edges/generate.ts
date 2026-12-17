// From repo root: node --import tsx native/broker/tests/oracles/rt-edges/generate.ts
// Every external command goes to a recording double. No tmux, nvim, Git or provider runs.
import { readFileSync, statSync, writeFileSync } from "node:fs";
import { launchCockpit, preflightCockpit, detachCockpit, inspectCockpitPanes } from "../../../../../src/tmux/cockpit.js";
import { openInteractiveShell } from "../../../../../src/tmux/interactive-shell.js";
import { createFleetNvimLayoutHooks, rebalanceNvimLayoutFromHook } from "../../../../../src/nvim/layout-hook.js";
import childProcess from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { callNvim } from "../../../../../src/nvim/bridge.js";
import { NvimBindingService } from "../../../../../src/broker/nvim-binding-service.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import { appServer } from "./server.js";

const fixture: Record<string, unknown> = {};
const id = "11111111-1111-4111-8111-111111111111";
const cwd = "/trees/仓库";
const cliPath = "/test/cli's $file";
const nodePath = "/test/node";
const hostPaneId = "%1";
const preflight = () => ({ hostPaneId, tmuxVersion: "tmux 3.6a", presentationCommand: "switch-client" as const });
const cockpit = { nodePath, cliPath, cwd, orchestratorSessionId:id };
const row = [
  "%3\t0\t103\t0\t40\t99\tnvim\tnvim",
  "%1\t0\t0\t0\t40\t54\tnode\tcli dashboard",
  "%2\t0\t55\t0\t40\t47\tnode\tcli attach " + id,
].join("\n");
function recorder(key:string, outputs:(string|number)[]) {
  const calls: unknown[]=[];
  fixture[key]=calls;
  return (program:string, args:string[], options?:{stdio?:string})=>{
    const output=outputs.shift();
    if (output===undefined) throw new Error("Missing canned answer " + args[0]);
    const status=typeof output==="number"?output:0;
    const stdout=typeof output==="string"?output:"";
    calls.push({program,args,mode:options?.stdio??"capture",status,stdout});
    return {status,stdout};
  };
}
{
  const spawnSync=recorder("managed",["tmux 3.6a",1,0,1,0,0,1,0,"%7 2 node script"]);
  launchCockpit({...cockpit,spawnSync,preflight:preflightCockpit({spawnSync,insideTmux:false})});
  detachCockpit({spawnSync});
  fixture.inspected=inspectCockpitPanes({spawnSync});
}
{
  const spawnSync=recorder("host",["tmux 3.6a","%1","@8","@8","%9\t1\t"+id,0,"@8","%8\t0\t"+id,0]);
  const check=preflightCockpit({spawnSync,insideTmux:true});
  launchCockpit({...cockpit,spawnSync,preflight:check});
  launchCockpit({...cockpit,spawnSync,preflight:check});
}
{
  const spawnSync=recorder("rollback",[1,0,0,1,1]);
  try {launchCockpit({...cockpit,spawnSync,preflight:{tmuxVersion:"3",presentationCommand:"switch-client"}})}
  catch(e){fixture.rollbackError=(e as Error).message}
}
for(const shell of ["zsh","bash","fish"]){
  await openInteractiveShell("/",{shell:"/test/"+shell,insideTmux:true,zdotdir:"/my dot",spawnSync:(program,args)=>{
    const dir=args.find(a=>a.startsWith("CYBERDECK_SHELL_CWD="))?.split("=")[1]?.slice(0,-10);
    const hook=dir===undefined?undefined:dir+(shell==="bash"?"/bash-init":"/.zshenv");
    fixture[shell]={program,args:args.map(a=>a===process.execPath?nodePath:dir?a.replaceAll(dir,"<tmp>"):a),
      ...(hook?{hook:readFileSync(hook,"utf8"),mode:statSync(hook).mode&0o777}:{})};
    return {status:3};
  }});
}
{
  const spawnSync=recorder("hooks",["@8"," Sun Jan 1 node cli \n",0,0,0,0,"202\t40\t0",row,0,0,"@8",0,0,0,0]);
  const hooks=createFleetNvimLayoutHooks({spawnSync,preflight,cliPath,nodePath,fleetPid:42,hookPath:"/test:/a b"});
  hooks.install([id]);hooks.remove();
}
{
  const identity=JSON.stringify({pid:42,cliPath,fingerprint:"node cli"});
  const spawnSync=recorder("hookExit",["%1",identity,"node cli","201\t40\t0",row.split("\n").slice(1).join("\n").replace("cli attach",'"'+cliPath+'" attach'),0]);
  rebalanceNvimLayoutFromHook({spawnSync,windowId:"@8",cliPath});
}
const diff="--- a/a.ts\n+++ b/a.ts\n@@ -1 +2,3 @@ fn 'one'\n@@ -2,4 +0,0 @@\n--- a/gone\n+++ /dev/null\n";
const untracked="π\0z\0😀\0\ue000\0";
const outputs=["true","origin/main","abc","def",diff,untracked];
// Install the double before importing the modules that promisify execFile.
let capture: ReturnType<typeof recorder>;
const original=childProcess.execFile;
const fakeExec=(program:string,args:string[],options:{timeout:number,maxBuffer:number},done:(e:null,value:unknown)=>void)=>{
  if(program!=="git" || options.timeout!==30_000 || options.maxBuffer!==16*1024*1024) throw new Error("unexpected command");
  done(null,capture(program,args,{stdio:"trustedGit"}));
};
childProcess.execFile=fakeExec as unknown as typeof original;
syncBuiltinESMExports();
const {worktreeChanges}=await import("../../../../../src/nvim/worktree-changes.js");
const {openCheckoutInNvim,openWorktreeInNvim}=await import("../../../../../src/nvim/open-worktree.js");
const changes=(path:string)=>{
  capture=recorder("git",[...outputs]);
  return worktreeChanges(path);
};
const session={id,cwd,name:" 测试 ",executionState:"starting"} as SessionRecord;
const common={uid:99,hostPaneId,worktreeExists:()=>true,changes};
fixture.opened=await openWorktreeInNvim({...common,session,
  spawnSync:recorder("open",["@8","%1\t0\tnode\n%8\t1\tnvim","%2\t0\t100\n%3\t0\t100","%3\n","202\t40\t0",row,0,0,"ok"]),
  spawn:{socketExists:()=>true},layout:{enabled:true,orchestratorSessionIds:[id]}});
fixture.checkout=await openCheckoutInNvim({...common,checkout:cwd,sessions:[session],
  spawnSync:recorder("checkoutCalls",["@8","%3\t0\tnvim","ok"])});
let update: ((id:string)=>void)|undefined;
const refresh=recorder("refresh",["ok"]);
const service=new NvimBindingService({sessions:{get:()=>session},onSessionUpdate:listener=>{update=listener;return ()=>{}},
  changes,notify:options=>{callNvim({...options,spawnSync:refresh})}});
service.start();
fixture.binding=service.bind({sessionId:id,address:" /tmp/cyberdeck-nvim-99/pane-3.sock ",live:true});
Object.assign(session,{executionState:"exited"});
update?.(id);await service.settled();service.stop();
childProcess.execFile=original;
syncBuiltinESMExports();
fixture.server=await appServer();
writeFileSync(new URL("./expected.json",import.meta.url),JSON.stringify(fixture)+"\n");

