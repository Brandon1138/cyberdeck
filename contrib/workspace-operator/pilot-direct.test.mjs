import test from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync, utimesSync } from "node:fs";
import { join } from "node:path";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { createDeck, createRelay, readCommand } from "./pilot-core.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { describe, loadDirect, selection } from "./pilot-catalog.mjs";
import { replyKey, postAnswer, listenForAnswers, supportsWorkspaceReply } from "./pilot-answer.mjs";
import { review } from "./pilot-orc.mjs";

const catalog=["codex","claude","antigravity","cursor"].map((provider,i)=>({
  provider,models:[["code-1"],["sonnet","fable"],["gemini-1-high","gemini-1-low"],["grok-1-high","claude-fable-high"]][i],
  efforts:i===3?[]:["low","high"],approvalModes:i===3?["auto"]:["prompt"],source:"provider-query",
  modelEfforts:i===0?{"code-1":["low"]}:undefined,
}));
const settings={identity:"a".repeat(32),armedAt:10,workspaces:{pilot:"/scratch"},catalog};
const cmd=(data={})=>({kind:"cyberdeck-pilot-v1",id:randomUUID(),...data});
const start=(data={})=>cmd({action:"start-worker",target:"test",workspace:"pilot",provider:"antigravity",
  model:"gemini-1-high",effort:"high",text:"Acknowledge this test",...data});
function envelope(c,n=1) {
  return {number:n,issueId:"node"+n,authorId:17,title:"501 pilot "+c.id,body:JSON.stringify(c),createdAt:new Date().toISOString()};
}
function fixture(t) {
  const root=realpathSync(mkdtempSync(join("/tmp","501-direct-")));
  const config={ownerId:17,armedAt:1,targets:{},direct:{identity:settings.identity,armedAt:10,workspaces:{pilot:root}}};
  writeFileSync(join(root,"providers.json"),JSON.stringify(catalog),{mode:0o600});
  const settingsForTest=loadDirect(root,config.direct);
  const rows=[],sends=[],launches=[],published=[],issues=[],warnings=[];
  const deck={
    async launchWorker(p) {
      launches.push(p);
      const r={...p,id:randomUUID(),generation:1,executionState:"active"};
      rows.push(r);return r.id;
    },
    async promptSession(id,text) { sends.push([id,text]); },
    async rows(){return rows},
    async status(){return {strigoi:"held"}},
    async availability(){throw new Error("direct commands must be independent")},
  };
  const api={async list(){return issues},async check(){},async publish(i,p){published.push(p)}};
  let ledger,relay,direct,offset=0;
  function reopen() {
    direct?.close();ledger?.close();ledger=openLedger(join(root,"state.sqlite"));
    direct=createDirect({config,settings:settingsForTest,ledger,deck,api,clock:()=>Date.now()+offset});
    relay=createRelay({api,ledger,config,deck,direct,warn:(...a)=>warnings.push(a)});
    relay.recover();
  }
  reopen();
  t.after(()=>{direct.close();ledger.close();rmSync(root,{recursive:true,force:true})});
  const tick=async c=>{if(c)issues.push(envelope(c,issues.length+1));await relay.tick()};
  return {root,config,rows,sends,launches,issues,api,deck,tick,published,reopen,warnings,
    advance(ms){offset+=ms},settings:settingsForTest,get ledger(){return ledger}};
}

test("all four providers and exact effort rules, without Fable or fallback",()=>{
  assert.equal(describe(settings,cmd()).providers.length,4);
  assert.equal(selection(settings,start({provider:"codex",model:"code-1",effort:"low"})).approvalMode,"prompt");
  assert.equal(selection(settings,start({provider:"claude",model:"sonnet"})).model,"sonnet");
  assert.equal(selection(settings,start()).effort,"high");
  assert.equal(selection(settings,{provider:"cursor",model:"grok-1-high"}).approvalMode,"prompt");
  for (const bad of [{model:"default"},{effort:"low"},{provider:"cursor",model:"grok-1-high"},
    {provider:"claude",model:"fable"},{provider:"codex",model:"code-1"}])
    assert.equal(selection(settings,start(bad)),null);
  const page=describe(settings,{provider:"antigravity",search:"HIGH"});
  assert.equal(page.approvalMode,"prompt");assert.equal(page.sandbox,"read-only");
  assert.deepEqual(page.models,[{model:"gemini-1-high",efforts:["high"]}]);
});
test("no arbitrary paths, grant changes, hidden options, older messages or resident alias",t=>{
  const {config}=fixture(t);
  for (const field of [{scope:"fleet"},{approval:"yes"},{cwd:"/"},{sandbox:"workspace-write"},
    {target:"strigoi"},{workspace:"../private"},{model:"--help"},{provider:"invalid/provider"},{executable:"/bin/sh"}])
    assert.equal(readCommand(envelope(start(field)),config),null);
  assert.equal(readCommand({...envelope(start()),createdAt:new Date(3).toISOString()},config),null);
  assert.equal(readCommand(envelope(start()),{...config,direct:null}),null);
});
test("worker starts exactly once, follow-up, status and explicit answer survive restart while resident held",async t=>{
  const x=fixture(t), first=start({provider:"codex",model:"code-1",effort:"low"});
  await x.tick(first);x.reopen();await x.tick();
  assert.equal(x.launches.length,1);assert.equal(x.sends.length,1);
  assert.equal(x.sends[0][0],x.rows[0].id);
  assert.ok(x.sends[0][1].includes("501-reply-"+first.id+".txt"));
  assert.deepEqual(x.published.map(p=>p.status),["started","sending","forwarded"]);
  const file=join(x.rows[0].cwd,"501-reply-"+first.id+".txt");
  writeFileSync(file,"Received"); utimesSync(file,1000,1000);
  await x.tick();assert.equal(x.published.at(-1).text,"Received");
  await x.tick(cmd({action:"message",target:"test",text:"Again",inReplyTo:first.id}));
  assert.equal(x.sends.length,2);assert.equal(x.sends[1][0],x.rows[0].id);
  await x.tick(cmd({action:"result",requestId:first.id}));
  assert.equal(JSON.parse(x.published.at(-1).text).text,"Received");
  await x.tick(cmd({action:"status",target:"test"}));
  assert.equal(JSON.parse(x.published.at(-1).text).sessionId,x.rows[0].id);
  await x.tick(start());assert.equal(x.published.at(-1).status,"rejected");
  assert.equal(x.launches.length,1);
  assert.deepEqual(x.warnings,[]);
});
test("Orc request has no launch until independent human approval and never asks Strigoi",async t=>{
  const x=fixture(t);
  const request=start({action:"start-orc",model:"sonnet",provider:"claude"});
  await x.tick(request);x.reopen();await x.tick();
  assert.equal(x.published[0].status,"approval");
  assert.equal(x.ledger.session("test").phase,"approval");
  await x.tick(cmd({action:"message",target:"test",text:"YES"}));
  assert.equal(x.sends.length+x.launches.length,0);
  assert.equal(x.ledger.session("test").phase,"approval");
});
test("uncertain launch never retries, even for the same alias after restart",async t=>{
  const x=fixture(t); let count=0;x.deck.launchWorker=async()=>{count++;throw new Error()};
  await x.tick(start());assert.equal(x.published.at(-1).status,"unknown");
  x.reopen();await x.tick(start());
  assert.equal(count,1);assert.equal(x.sends.length,0);
});
test("a lost response reconciles only the exact row, disallows recycled generations and untrusted output",async t=>{
  const x=fixture(t),native=x.deck.launchWorker,first=start();
  x.deck.launchWorker=async p=>{await native(p);throw new Error()};
  await x.tick(first);assert.equal(x.sends.length,1);
  symlinkSync(join(x.root,"providers.json"),join(x.rows[0].cwd,"501-reply-"+first.id+".txt"));
  x.rows[0].generation++;
  await x.tick(cmd({action:"message",target:"test",text:"Hi"}));
  assert.equal(x.sends.length,1);assert.equal(x.published.at(-1).status,"rejected");
  assert.ok(!x.published.some(p=>p.status==="reply"));
});
test("mismatched launch, duplicate rows and withdrawn issues never receive prompts",async t=>{
  for (const mode of ["effort","duplicate","withdrawn"]) {
    const x=fixture(t), native=x.deck.launchWorker;
    x.deck.launchWorker=async p=>{
      const id=await native(p);
      if(mode==="effort")x.rows[0].effort="low";
      if(mode==="duplicate")x.rows.push({...x.rows[0],id:randomUUID()});
      return id;
    };
    if(mode==="withdrawn")x.api.check=async()=>{throw new Error("closed")};
    await x.tick(start());assert.equal(x.sends.length,0);
    if(mode==="withdrawn")assert.equal(x.launches.length,0);
  }
});
test("CLI uses independent top-level launches and exact selections, no actor, parent or shell",async()=>{
  const seen=[];
  const deck=createDeck({cyberdeckPath:"/example/cyberdeck",targets:{},run:async(path,args,options)=>{
    assert.equal(options.shell,false);seen.push(args);return {stdout:""};
  }});
  await deck.launchWorker({provider:"cursor",model:"grok-1-high",cwd:"/a b",name:"pilot",approvalMode:"prompt",sandbox:"workspace-write"});
  assert.deepEqual(seen[0],["start","--provider","cursor","--model","grok-1-high","--cwd","/a b",
    "--name","pilot","--sandbox","workspace-write","--approval-mode","prompt"]);
});

test("a missing answer generates one reminder without scraping previews or polling the Fleet",async t=>{
  const x=fixture(t), first=start();
  await x.tick(first);
  assert.equal(x.launches[0].sandbox,"read-only");
  assert.ok(!x.sends[0][1].includes(replyKey(settings.identity,first.id)));
  assert.ok(!x.sends[0][1].includes(x.root));
  x.rows[0].latestPreview="private";
  let scans=0;x.deck.rows=async()=>{scans++;return x.rows};
  x.advance(125000);await x.tick();x.reopen();await x.tick();
  assert.equal(scans,0);assert.equal(x.published.filter(p=>p.status==="progress").length,1);
  assert.equal(x.sends.length,1);assert.equal(JSON.stringify(x.published).includes("private"),false);
  await x.tick(cmd({action:"status",target:"test"}));
  const status=JSON.parse(x.published.at(-1).text);
  assert.equal(status.state,"active");
  assert.deepEqual(status.latestRequest,{id:first.id,status:"progress"});
});

test("the reply path is bounded in bytes and a long root refuses launch before spending quota",async t=>{
  const x=fixture(t), first=start();
  assert.ok(supportsWorkspaceReply(join("/"+"a".repeat(51),first.id),first.id));
  x.settings.workspaces.pilot="/"+"é".repeat(26);
  await x.tick(first);
  assert.equal(x.published.at(-1).status,"rejected");assert.equal(x.launches.length,0);
});

test("each workspace reply socket accepts only its own request even with another valid key",async t=>{
  const x=fixture(t), first=start(), next=cmd({action:"message",target:"test",text:"Follow up"});
  await x.tick(first);await x.tick(next);
  const socket=join(x.rows[0].cwd,".r"+first.id.slice(0,8));
  await assert.rejects(postAnswer(socket,next.id,replyKey(settings.identity,next.id),"wrong channel"));
  assert.equal(x.ledger.get(next.id).events.at(-1).packet.status,"forwarded");
  await postAnswer(socket,first.id,replyKey(settings.identity,first.id),"right channel");
  assert.equal(x.ledger.get(first.id).events.at(-1).packet.status,"reply");
});

test("the real workspace client delivers a quoted answer after restart, then a distinct follow-up",async t=>{
  const x=fixture(t), first=start();
  await x.tick(first);
  const run=async (idx,answer)=>{
    const name=x.sends[idx][1].match(/^node (\.\/501-reply-[a-f0-9]{8}\.mjs) 'ANSWER'$/m)?.[1];
    assert.ok(name);
    return promisify(execFile)(process.execPath,[name,answer],{cwd:x.rows[0].cwd,timeout:5000});
  };
  x.reopen();await x.tick();
  assert.equal((await run(0,"STANDING BY")).stdout.trim(),"queued");
  await x.tick();assert.equal(x.published.at(-1).text,"STANDING BY");
  await assert.rejects(run(0,"replay"));
  await x.tick(cmd({action:"message",target:"test",inReplyTo:first.id,text:"Next"}));
  const answer="It's ready\n$(safe as plain text)";
  await run(1,answer);await x.tick();
  assert.equal(x.published.at(-1).text,answer);
  assert.equal(x.sends.length,2);assert.equal(x.launches.length,1);
});

test("the private reply client can answer one sent read-only task, never issue a command",async t=>{
  const x=fixture(t), first=start();
  await x.tick(first);
  const socket=join(x.root,"answer.sock"),key=replyKey(settings.identity,first.id);
  const server=await listenForAnswers(x.root,{settings,ledger:x.ledger});
  try {
    await assert.rejects(postAnswer(socket,first.id,"invalid","yes"));
    await assert.rejects(postAnswer(socket,randomUUID(),key,"forged"));
    await assert.rejects(postAnswer(socket,first.id,key,"a".repeat(3001)));
    await postAnswer(socket,first.id,key,"answer");
    await postAnswer(socket,first.id,key,"answer");
    await assert.rejects(postAnswer(socket,first.id,key,"second answer"));
    await x.tick();
    assert.deepEqual(x.published.filter(p=>p.status==="reply").map(p=>p.text),["answer"]);
    assert.equal(x.launches.length,1);
  } finally {await new Promise(resolve=>server.close(resolve));}
});

async function operator(t,provider="claude") {
  const x=fixture(t);
  const model={claude:"sonnet",cursor:"grok-1-high",antigravity:"gemini-1-high"}[provider];
  const request=start({action:"start-orc",model,provider});
  if (provider==="cursor") delete request.effort;
  const calls=[];
  await x.tick(request);
  const context={...x,id:request.id,ask:async()=>"yes",enabled:async()=>true,
    create:async params=>{
      calls.push(params);
      const id=randomUUID();
      x.rows.push({...params,kind:"orchestrator",id,name:"Fleet Orc",generation:1,executionState:"active",
        orchestratorScope:"fleet",sandbox:provider==="claude"?"workspace-write":"read-only"});
      return {sessionId:id};
    }};
  return {x,context,calls,request};
}

test("operator confirms the displayed brief once and the alias follows the verified new Fleet Orc",async t=>{
  const {x,context,calls,request}=await operator(t);
  assert.equal(await review({...context,ask:async shown=>{
    assert.equal(shown.brief,request.text);assert.equal(shown.id,request.id);
    assert.equal(shown.provider,"claude");return "YES";
  }}),"ready");
  assert.deepEqual(calls,[{scope:"fleet",projectRoot:null,cwd:join(x.root,request.id),provider:"claude",model:"sonnet",effort:"high",approvalMode:"prompt"}]);
  assert.equal(x.sends.length,0);
  await x.tick();
  assert.equal(x.ledger.session("test").sessionId,x.rows[0].id);
  assert.equal(x.sends[0][0],x.rows[0].id);
  await assert.rejects(review(context));
  await x.tick(cmd({action:"message",target:"test",text:"Follow up"}));
  assert.equal(x.sends[1][0],x.rows[0].id);
  assert.equal(calls.length,1);
});
for (const provider of ["cursor","antigravity"]) {
  test(provider+" Fleet Orc hands off one brief and receives an answer after the approver exits",async t=>{
    const {x,context,calls,request}=await operator(t,provider);
    assert.equal(describe(x.settings,{provider}).orcSandbox,"read-only");
    assert.equal(await review(context),"ready");
    assert.equal(calls[0].approvalMode,"prompt");assert.equal(x.sends.length,0);
    x.reopen();await x.tick();await x.tick();
    assert.equal(x.sends.length,1);
    const helper=x.sends[0][1].match(/^node (\.\/501-reply-[a-f0-9]{8}\.mjs) 'ANSWER'$/m)?.[1];
    assert.ok(helper);
    await promisify(execFile)(process.execPath,[helper,"ready"],{cwd:x.rows[0].cwd,timeout:5000});
    await x.tick();assert.equal(x.ledger.get(request.id).events.at(-1).packet.status,"reply");
    assert.equal(calls.length,1);
  });
}
test("a mismatched Orc permission at launch or before delivery never receives the brief",async t=>{
  for (const phase of ["launch","handoff"]) {
    const {x,context}=await operator(t);
    const launch=context.create;
    await review({...context,create:async params=>{
      const r=await launch(params);
      if (phase==="launch") x.rows[0].approvalMode="auto";
      return r;
    }});
    if (phase==="handoff") x.rows[0].approvalMode="auto";
    await x.tick();assert.equal(x.sends.length,0);
    assert.equal(x.published.at(-1).status,phase==="launch"?"unknown":"rejected");
  }
});
test("a decline cannot be reopened by a later yes",async t=>{
  for (const answer of ["no","yes to any","",null]) {
    const {x,context,calls}=await operator(t);
    assert.equal(await review({...context,ask:async()=>answer}),"declined");
    await assert.rejects(review(context));
    assert.equal(x.ledger.session("test").phase,"rejected");assert.equal(calls.length,0);
  }
});
test("no ambient approvals, stale decisions, withdrawn issues or disabled grant can create a peer",async t=>{
  const {x,context,calls}=await operator(t);
  await assert.rejects(review({...context,enabled:async()=>false}));
  await assert.rejects(review({...context,clock:()=>Date.now()+901000}));
  await assert.rejects(review({...context,ask:async()=>{x.api.check=async()=>{throw new Error("withdrawn")};return "yes"}}));
  assert.equal(calls.length,0);
  assert.equal(x.ledger.session("test").phase,"approval");
});
test("an expired approval is reported exactly once and cannot authorize a launch",async t=>{
  const {x,context,calls}=await operator(t);
  x.advance(901000);await x.tick();x.reopen();await x.tick();
  assert.deepEqual(x.published.map(p=>p.status),["approval","rejected"]);
  await assert.rejects(review(context));
  assert.equal(calls.length,0);
});
test("lost validation between launch and send records ambiguity without resubmitting",async t=>{
  const x=fixture(t),first=start();let checks=0;
  x.api.check=async()=>{if (++checks===3)throw new Error("transport lost")};
  await x.tick(first);x.reopen();await x.tick();
  assert.deepEqual(x.published.map(p=>p.status),["started","unknown"]);
  assert.equal(x.launches.length,1);assert.equal(x.sends.length,0);
});
test("a crash after recording sending preserves ambiguity and never redelivers",async t=>{
  const x=fixture(t),first=start();
  x.ledger.reserve(envelope(first),first);
  x.ledger.append(first.id,"sending","armed");
  x.reopen();await x.tick(first);x.reopen();await x.tick();
  assert.deepEqual(x.published.map(p=>p.status),["sending","unknown"]);
  assert.deepEqual(x.sends,[]);assert.deepEqual(x.launches,[]);
});
test("a file from a replaced session is withheld",async t=>{
  const x=fixture(t), first=start({provider:"codex",model:"code-1",effort:"low"});
  await x.tick(first);
  const file=join(x.rows[0].cwd,"501-reply-"+first.id+".txt");
  writeFileSync(file,"Stale reply");utimesSync(file,1000,1000);x.rows[0].generation++;
  await x.tick();assert.equal(x.published.at(-1).status,"forwarded");
});
test("lost operator launch response never permits another create, even on a second connection",async t=>{
  const {x,context,calls}=await operator(t);
  const lost=async()=>{calls.push(true);throw new Error()};
  assert.equal(await review({...context,create:lost}),"unknown");
  x.reopen();
  await assert.rejects(review({...context,ledger:x.ledger,create:lost}));
  assert.equal(calls.length,1);
});
