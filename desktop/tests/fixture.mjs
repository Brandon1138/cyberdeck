import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import { createConnection } from "node:net";
import { mkdirSync, mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync, copyFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
const repo=fileURLToPath(new URL("../../",import.meta.url));
export async function until(description, check, ms=22000) {
  const end=Date.now()+ms;
  while(Date.now()<end) { const result=await check(); if(result)return result; await delay(120); }
  throw Error("Timed out waiting for "+description);
}
export async function fixture(){
  const root=mkdtempSync("/private/tmp/cd-desk-");
  const at=(...parts)=>join(root,...parts);
  const socket=at("broker.sock");
  const env={HOME:at("home"),CODEX_HOME:at("home/.codex"),PATH:at("bin"),TMPDIR:root,
    CYBERDECK_BROKER_SOCKET:socket,LANG:"en_US.UTF-8",XDG_STATE_HOME:at("state")};
  for(const d of ["home/.codex","state","bin","Example/src","dist/native"]) mkdirSync(at(d),{recursive:true,mode:0o700});
  writeFileSync(at("alive"),"");
  writeFileSync(at("home/.codex/auth.json"),"{}",{mode:0o600});
  writeFileSync(at("Example/README.md"),"# Example\n\nIsolated Cyberdeck Desktop fixture.\n");
  writeFileSync(at("Example/src/main.rs"),'//! A small example workspace.\n\nfn main() {\n    let fleet = ["Orc", "Worker"];\n    for agent in fleet {\n        println!("Hello, {agent}");\n    }\n}\n');
  for(const name of ["codex","node"])writeFileSync(at("bin",name),"#!"+process.execPath+"\n"+readFileSync(new URL("./provider.cjs",import.meta.url),"utf8"),{mode:0o700});
  const broker=at("dist/native/cyberdeck-broker");
  copyFileSync(resolve(repo,"native/target/debug/cyberdeck-broker"),broker);
  let child,exited;
  const start=()=>{
    child=spawn(broker,["--socket-path",socket,"--state-dir",at("state")],{cwd:root,env,stdio:["ignore","ignore","inherit"]});
    exited=once(child,"exit");
  };
  start();
  const rpc=(method,params={})=>new Promise((done,fail)=>{
    const c=createConnection(socket);let buffer="";
    c.setTimeout(15000,()=>c.destroy(Error("timeout")));
    c.on("error",fail).on("close",()=>fail(Error("closed")));
    c.on("connect",()=>c.write(JSON.stringify({type:"request",id:1,method,params})+"\n"));
    c.on("data",chunk=>{
      buffer+=chunk;
      if(buffer.includes("\n")){
        const reply=JSON.parse(buffer.split("\n")[0]);c.destroy();
        if(reply.ok)done(reply.result);else fail(Error(JSON.stringify(reply.error)));
      }
    });
  });
  // Stops only the broker this fixture spawned. Its state directory survives.
  const stop=async()=>{
    if(child.exitCode===null && !child.signalCode)child.kill("SIGTERM");
    await exited;
  };
  const online=()=>until("private broker",async()=>{
    if(child.exitCode!==null || child.signalCode)throw Error("Private broker exited early");
    return existsSync(socket)&&(await rpc("broker.status").catch(()=>null))?.pid===child.pid;
  });
  const restart=async()=>{await stop();start();await online();};
  const close=async()=>{await stop();rmSync(root,{recursive:true,force:true});};
  const cli=(...args)=>execFileSync(process.execPath,[join(repo,"dist/src/cli.js"),...args],{env,cwd:root,encoding:"utf8",timeout:90000}).trim();
  try{
    await online();
    const cwd=at("Example");
    const plan=["--provider","codex","--cwd",cwd,"--model","gpt-5.6-sol","--effort","high","--sandbox","read-only"];
    const id=cli("start",...plan,"--name","Workspace tour");
    assert.match(id,/^[a-f0-9-]{36}$/);
    const worker=cli("delegate","--parent",id,...plan,"--name","Review the example");
    cli("send","--when-ready","1",id,"Give me a workspace tour.");
    const release=()=>writeFileSync(at("release"),"");
    const approve=()=>writeFileSync(at("approve"),"");
    const inbox=()=>existsSync(at("inbox"))?readFileSync(at("inbox"),"utf8").trim().split("\n").map(s=>JSON.parse(s)):[];
    const turns=async sessionId=>{
      const found=[];
      for(let afterCursor=0;;){
        const page=await rpc("thread.read",{sessionId,afterCursor,limit:100});
        found.push(...page.events.filter(e=>e.kind==="turn"));
        if(page.events.length<100)return found;
        afterCursor=page.nextCursor;
      }
    };
    return {root,at,id,worker,cli,rpc,env,socket,cwd,close,release,approve,inbox,turns,stop,restart};
  }catch(e){await close();throw e;}
}
if(process.argv[1]===fileURLToPath(import.meta.url)){
  const f=await fixture();
  console.log(JSON.stringify({socket:f.socket,id:f.id,worker:f.worker}));
  console.log(JSON.stringify((await f.rpc("fleet.snapshot")).snapshot.threads.map(t=>[t.record.name,t.record.generation,t.runtimePresence,t.record.cwd])));
  await delay(5200);
  console.log(JSON.stringify(await f.rpc("thread.read",{sessionId:f.id})).slice(-1600));
  if(process.argv.includes("--hold")){
    console.log("Press Return to close only this fixture.");
    process.stdin.resume();
    await Promise.race([once(process.stdin,"data"),delay(1800000,undefined,{ref:false})]);
    process.stdin.pause();
  }
  await f.close();
}
