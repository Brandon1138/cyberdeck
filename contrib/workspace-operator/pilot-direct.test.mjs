import test from "node:test";
import assert from "node:assert/strict";
import { randomUUID, generateKeyPairSync } from "node:crypto";
import { signDecision } from "./pilot-dot.mjs";
import { existsSync, lstatSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync, utimesSync } from "node:fs";
import { join } from "node:path";
import { execFile, spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { once } from "node:events";
import { promisify } from "node:util";
import { createDeck, createRelay, readCommand } from "./pilot-core.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { describe, loadDirect, selection } from "./pilot-catalog.mjs";
import { replyKey, postAnswer, listenForAnswers, supportsWorkspaceReply } from "./pilot-answer.mjs";
import { review } from "./pilot-orc.mjs";

const catalog=["codex","claude","antigravity","cursor","grok"].map((provider,i)=>({
  provider,models:[["code-1"],["sonnet","fable"],["gemini-1-high","gemini-1-low","gemini-orchestrator"],["grok-1-high","claude-fable-high"],["sample-grok"]][i],
  efforts:i>=3?[]:["low","high"],approvalModes:i===3?["auto"]:i===1?["prompt","auto"]:["prompt"],source:"provider-query",
  modelEfforts:i===0?{"code-1":["low"]}:undefined,
}));
const settings={identity:"a".repeat(32),armedAt:10,workspaces:{pilot:"/scratch"},catalog};
const cmd=(data={})=>({kind:"cyberdeck-pilot-v1",id:randomUUID(),...data});
const start=(data={})=>cmd({action:"start-worker",target:"test",workspace:"pilot",provider:"antigravity",
  model:"gemini-1-high",effort:"high",text:"Acknowledge this test",...data});
function envelope(c,n=1) {
  return {number:n,issueId:"node"+n,authorId:17,title:"501 pilot "+c.id,body:JSON.stringify(c),createdAt:new Date().toISOString()};
}
function fixture(t,pair) {
  const root=realpathSync(mkdtempSync(join("/tmp","501-direct-")));
  const config={ownerId:17,armedAt:1,targets:{},direct:{identity:settings.identity,armedAt:10,workspaces:{pilot:root}}};
  if (pair) {
    config.repoId=1001;
    config.direct.dot={publicKey:pair.publicKey.export({type:"spki",format:"der"}).toString("base64url"),armedAt:10};
  }
  writeFileSync(join(root,"providers.json"),JSON.stringify(catalog),{mode:0o600});
  const settingsForTest=loadDirect(root,config.direct);
  const rows=[],sends=[],launches=[],published=[],issues=[],warnings=[];
  const deck={
    async capabilities(){return settingsForTest.catalog},
    async peerEnabled(){return pair?.enabled!==false},
    async launchWorker(p) {
      launches.push(p);
      const r={...p,id:randomUUID(),generation:1,executionState:"active"};
      rows.push(r);return {...r};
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
    const options={config,settings:settingsForTest,ledger,deck,api,clock:()=>Date.now()+offset};
    direct=createDirect({...options,reviewDot:pair?async ({decision,decisionIssue})=>review({
      ...options,id:decision.requestId,decision,decisionIssue,enabled:async()=>pair.enabled!==false,
      create:async params=>{
        launches.push(params);
        if (pair.lost) throw Error("No response");
        const id=randomUUID();
        rows.push({...params,kind:"orchestrator",id,name:"Fleet Orc",generation:1,executionState:"active",
          orchestratorScope:"fleet",sandbox:["antigravity","grok"].includes(params.provider)?"read-only":"workspace-write"});
        return {...rows.at(-1)};
      },
    }):undefined});
    relay=createRelay({api,ledger,config,deck,direct,warn:(...a)=>warnings.push(a)});
    relay.recover();
  }
  reopen();
  t.after(()=>{direct.close();ledger.close();rmSync(root,{recursive:true,force:true})});
  const tick=async c=>{if(c)issues.push(envelope(c,issues.length+1));await relay.tick()};
  return {root,config,rows,sends,launches,issues,api,deck,tick,published,reopen,warnings,
    advance(ms){offset+=ms},settings:settingsForTest,get ledger(){return ledger}};
}

test("model pages share only the current poll's role-specific discovery, never launch checks",async t=>{
  const x=fixture(t),calls=[];
  x.deck.capabilities=async orc=>{calls.push(orc);return x.settings.catalog};
  for(const provider of ["grok","cursor","grok","claude"])
    x.issues.push(envelope(cmd({action:"models",provider}),x.issues.length+1));
  await x.tick();
  assert.deepEqual(calls,[false,true]);
  assert.equal(x.published.filter(p=>p.status==="completed").length,4);
  await x.tick(cmd({action:"models",provider:"grok"}));
  assert.deepEqual(calls,[false,true,false,true]);
  await x.tick(start({action:"start-orc",model:"sample-grok",provider:"grok",effort:undefined}));
  assert.deepEqual(calls,[false,true,false,true,true]);
});

test("a new Claude or Codex folder is vouched for only while its launch runs",async t=>{
  const x=fixture(t),state=join(x.root,"broker-state");
  const store=join(state,"orchestration","created-workspaces"),seen=[];
  const launch=x.deck.launchWorker;
  x.deck.launchWorker=async p=>{
    const file=join(store,p.id+".json");
    if (existsSync(file)) {
      const {dev,ino}=lstatSync(p.cwd,{bigint:true});
      assert.deepEqual(JSON.parse(readFileSync(file,"utf8")),{cwd:p.cwd,dev:String(dev),ino:String(ino)});
      assert.equal(lstatSync(file).mode&0o777,0o600);
      assert.equal(lstatSync(store).mode&0o777,0o700);
      assert.deepEqual(readdirSync(p.cwd),[]);
    }
    seen.push([p.provider,existsSync(file)]);
    if (seen.length===4) throw Object.assign(new Error("lost"),{stage:"connect"});
    return launch(p);
  };
  const codex={provider:"codex",model:"code-1",effort:"low"};
  await x.tick(start({target:"first",...codex}));
  x.settings.brokerState=state;
  await x.tick(start({target:"second",...codex}));
  await x.tick(start({target:"third",provider:"grok",model:"sample-grok",effort:undefined}));
  await x.tick(start({target:"fourth",provider:"claude",model:"sonnet"}));
  assert.deepEqual(seen,[["codex",false],["codex",true],["grok",false],["claude",true]]);
  assert.deepEqual(readdirSync(store),[]);
  // A receipt that cannot be written costs a prompt, never the launch.
  x.settings.brokerState=join(x.root,"providers.json");
  await x.tick(start({target:"fifth",...codex}));
  assert.deepEqual(seen.at(-1),["codex",false]);
  assert.equal(x.launches.length,4);
  assert.throws(()=>loadDirect(x.root,{...x.config.direct,brokerState:"relative"}),/absolute broker state/);
});

test("legacy broker discovery keeps Haiku workers but withholds unsupported Orc approvals",async t=>{
  const x=fixture(t);
  x.settings.catalog.find(p=>p.provider==="claude").models.push("haiku");
  x.deck.capabilities=async orc=>orc?[]:x.settings.catalog;
  await x.tick(cmd({action:"models"}));
  const summary=JSON.parse(x.published.at(-1).text).providers.find(p=>p.provider==="claude");
  assert.equal(summary.models,2);assert.deepEqual(summary.orcUnavailable,["haiku"]);
  await x.tick(cmd({action:"models",provider:"claude"}));
  const page=JSON.parse(x.published.at(-1).text);
  assert.deepEqual(page.orcUnavailable,["haiku"]);
  const item=page.models.find(m=>m.model==="haiku");
  assert.equal(item.worker,true);assert.equal(item.orc,false);
  await x.tick(start({action:"start-orc",provider:"claude",model:"haiku",effort:"low"}));
  assert.equal(x.published.at(-1).status,"rejected");
  assert.match(x.published.at(-1).text,/ORCHESTRATOR_SELECTION_UNSUPPORTED/);
  assert.equal(x.launches.length,0);
});

test("a stale Cursor export cannot authorize either role on Grok Build",async t=>{
  const x=fixture(t);
  const cursor=x.settings.catalog.find(p=>p.provider==="cursor");
  cursor.models=["grok-4.7-low"];
  const grok=x.settings.catalog.find(p=>p.provider==="grok");
  grok.models=["grok-4.7"];grok.efforts=["low"];grok.modelEfforts={"grok-4.7":["low"]};
  x.deck.capabilities=async()=>[{...cursor,source:"fallback-catalog",fallbackReason:"private details"},
    {...grok,models:["grok-4.7","other"],modelEfforts:{"grok-4.7":["low","high"]}}];
  await x.tick(cmd({action:"models"}));
  const response=JSON.parse(x.published.at(-1).text);
  const old=response.providers.find(p=>p.provider==="cursor");
  assert.equal(old.models,0);assert.equal(old.worker,false);assert.equal(old.orc,false);
  assert.equal(response.providers.find(p=>p.provider==="grok").models,1);
  for (const action of ["start-orc","start-worker"]) {
    const request=start({action,provider:"cursor",model:"grok-4.7-low"});
    delete request.effort;
    await x.tick(request);
    assert.equal(x.published.at(-1).status,"rejected");
    assert.match(x.published.at(-1).text,/CURSOR_LISTING_UNAVAILABLE/);
  }
  assert.equal(x.sends.length,0);assert.equal(x.launches.length,0);
  assert.doesNotMatch(JSON.stringify(x.published),/private details/);
  await x.tick(start({target:"fresh-grok",provider:"grok",model:"grok-4.7",effort:"low"}));
  assert.equal(x.launches.length,1);
  const {provider,model,effort,sandbox,approvalMode}=x.launches[0];
  assert.deepEqual({provider,model,effort,sandbox,approvalMode},
    {provider:"grok",model:"grok-4.7",effort:"low",sandbox:"read-only",approvalMode:"prompt"});
  assert.equal(x.sends.length,1);
});

test("Grok approval is rechecked against the Orc listing before launch and never replayed",async t=>{
  const {x,command,decide}=await paired(t,"grok");
  const decision=decide();
  x.deck.capabilities=async orc=>orc?[]:x.settings.catalog;
  await x.tick(decision);
  const final=x.ledger.get(command.id).events.at(-1).packet;
  assert.equal(final.status,"rejected");assert.match(final.text,/GROK_LISTING_UNAVAILABLE/);
  x.deck.capabilities=async()=>x.settings.catalog;
  x.reopen();await x.tick(decision);
  assert.equal(x.launches.length,0);assert.equal(x.sends.length,0);
});

test("model and effort drift fail closed, including failed and duplicate probes",async t=>{
  for (const mode of ["effort","model","duplicate","unavailable"]) {
    const x=fixture(t);
    const p=x.settings.catalog.find(p=>p.provider==="grok");
    p.efforts=["low"];p.modelEfforts={"sample-grok":["low"]};
    x.deck.capabilities=async()=>{
      if (mode==="unavailable") throw Error("private provider error");
      if (mode==="duplicate") return [p,p];
      return mode==="model"?[{...p,models:["other"]}]:[{...p,modelEfforts:{"sample-grok":[]}}];
    };
    await x.tick(start({provider:"grok",model:"sample-grok",effort:"low"}));
    assert.equal(x.published.at(-1).status,"rejected");
    assert.equal(x.launches.length,0);assert.equal(x.sends.length,0);
    assert.doesNotMatch(JSON.stringify(x.published),/private provider error/);
  }
});

test("all five providers and exact effort rules, without Fable or fallback",()=>{
  assert.equal(describe(settings,cmd()).providers.length,5);
  assert.equal(selection(settings,{provider:"grok",model:"sample-grok"}).sandbox,"read-only");
  assert.equal(selection(settings,{provider:"grok",model:"sample-grok",effort:"high"}),null);
  assert.equal(selection(settings,{provider:"grok",model:"grok-1-high"}),null);
  assert.equal(selection(settings,{provider:"antigravity",model:"gemini-orchestrator"}).effort,undefined);
  assert.equal(selection(settings,{provider:"antigravity",model:"gemini-orchestrator",effort:"low"}).effort,"low");
  assert.equal(selection({...settings,catalog:[{...catalog[4],source:"fallback-catalog"}]},
    {provider:"grok",model:"sample-grok"}),null);
  assert.equal(selection(settings,start({provider:"codex",model:"code-1",effort:"low"})).approvalMode,"prompt");
  assert.deepEqual(selection(settings,start({provider:"claude",model:"sonnet"})),
    {provider:"claude",model:"sonnet",effort:"high",sandbox:"workspace-write",approvalMode:"auto"});
  assert.equal(selection({...settings,catalog:[{...catalog[1],approvalModes:["prompt"]}]},
    start({provider:"claude",model:"sonnet"})),null);
  assert.equal(selection(settings,start()).effort,"high");
  assert.equal(selection(settings,{provider:"cursor",model:"grok-1-high"}).approvalMode,"prompt");
  for (const bad of [{model:"default"},{effort:"low"},{provider:"cursor",model:"grok-1-high"},
    {provider:"claude",model:"fable"},{provider:"codex",model:"code-1"}])
    assert.equal(selection(settings,start(bad)),null);
  const page=describe(settings,{provider:"antigravity",search:"HIGH"});
  assert.equal(page.approvalMode,"prompt");assert.equal(page.sandbox,"read-only");
  assert.deepEqual(page.models,[{model:"gemini-1-high",efforts:["high"]}]);
});
test("the model directory tells 501 how to reach a successor and which approval channel is active",async t=>{
  assert.deepEqual(describe(settings,{}).orcReview,{channel:"terminal"});
  const x=fixture(t,generateKeyPairSync("ed25519"));
  await x.tick(cmd({action:"models"}));
  const packet=x.published.at(-1),summary=JSON.parse(packet.text);
  assert.equal(packet.status,"completed");
  assert.equal(summary.contact.intent.relay,"acknowledge only");
  assert.equal(summary.contact.intent.prompt,"request work");
  assert.equal(summary.dispatch.steer,"message");
  assert.equal(summary.orcReview.channel,"paired-dot");
  assert.deepEqual(summary.orcReview.input,["command","approval","quote"]);
  assert.ok(packet.text.length<3000 && !packet.text.includes(x.root) &&
    !packet.text.includes(x.settings.dot.publicKey) && !packet.text.includes(x.settings.identity));
  assert.deepEqual(x.launches,[]);
  assert.deepEqual(x.sends,[]);
});
test("the private snapshot keeps exact Grok choices for both request types and rejects every Fable spelling",t=>{
  const {root,config}=fixture(t);
  const grok={...catalog[4],models:["sample-high","sample:2","plain","unknown","claude-fable-5","vendor:fable.5"],
    efforts:["low","high"],modelEfforts:{"sample-high":["low"],"sample:2":["high","unlisted"],plain:[]}};
  writeFileSync(join(root,"providers.json"),JSON.stringify([...catalog.slice(0,4),grok]),{mode:0o600});
  const local=loadDirect(root,config.direct);
  assert.deepEqual(describe(local,{provider:"grok"}).models,[
    {model:"sample-high",efforts:["low"]},{model:"sample:2",efforts:["high"]},
    {model:"plain",efforts:[]},{model:"unknown",efforts:[]},
  ]);
  for (const action of ["start-worker","start-orc"]) {
    const request=start({action,provider:"grok",model:"sample:2",effort:"high"});
    assert.deepEqual(readCommand(envelope(request),config),request);
    assert.equal(selection(local,request).effort,"high");
    const {effort,...defaultRequest}=request;
    for (const model of grok.models) {
      const permitted=["sample-high","sample:2","plain","unknown"].includes(model);
      assert.equal(!!selection(local,{...defaultRequest,model}),permitted);
      for (const choice of ["low","high","unlisted"])
        assert.equal(!!selection(local,{...request,model,effort:choice}),
          model==="sample-high" && choice==="low" || model==="sample:2" && choice==="high");
    }
  }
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
  x.deck.launchWorker=async p=>{await native(p);throw Object.assign(new Error(),{stage:"response"})};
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
test("direct methods cannot silently route around an unavailable broker through the CLI",async t=>{
  const {root}=fixture(t), seen=[];
  const deck=createDeck({direct:{brokerSocket:join(root,"absent.sock")},targets:{},
    run:async(_,args)=>{seen.push(args);return {stdout:"[]"}}});
  const plan={kind:"worker",provider:"cursor",model:"grok-1-high",cwd:root,name:"pilot",approvalMode:"prompt",sandbox:"workspace-write"};
  assert.throws(()=>deck.launchWorker(plan),{stage:"socket"});
  await assert.rejects(deck.rows(),{stage:"socket"});
  await assert.rejects(deck.promptSession(randomUUID(),"test",1),{stage:"socket"});
  await assert.rejects(deck.peerEnabled(root),{stage:"socket"});
  assert.deepEqual(seen,[]);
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

async function toolReply(cwd,id,text,method="reply_to_501") {
  const script=fileURLToPath(new URL("../../src/providers/relay-reply.ts",import.meta.url));
  const child=spawn(process.execPath,[script,cwd],{cwd,timeout:12000,stdio:"pipe"});
  const exit=once(child,"close");
  let reply="",errors="";
  child.stdout.on("data",chunk=>{reply+=chunk});
  child.stderr.on("data",chunk=>{errors+=chunk});
  const requests=[
    {method:"initialize",params:{protocolVersion:"2025-06-18"}},
    {method:"tools/list",params:{}},
    {method:"tools/call",params:{name:method,arguments:{requestId:id,text}}},
  ];
  child.stdin.end(requests.map((r,i)=>JSON.stringify({jsonrpc:"2.0",id:i+1,...r})).join("\n")+"\n");
  const [code]=await exit;
  assert.equal(code,0,errors);
  const responses=reply.trim().split("\n").map(line=>JSON.parse(line));
  assert.deepEqual(responses[1].result.tools.map(t=>t.name),["reply_to_501"]);
  return responses[2].result?.content[0].text??"refused";
}

test("the first MCP answer can arrive before the send command returns",async t=>{
  const x=fixture(t), first=start({provider:"grok",model:"sample-grok"});
  delete first.effort;
  const prompt=x.deck.promptSession;
  let answer;
  x.deck.promptSession=async (...args)=>{
    await prompt(...args);
    answer=await toolReply(x.rows[0].cwd,first.id,"immediate response");
  };
  await x.tick(first);
  assert.equal(answer,"queued");
  await x.tick();await x.tick();
  assert.deepEqual(x.published.filter(p=>p.status==="reply").map(p=>p.text),["immediate response"]);
  assert.equal(x.published.at(-1).status,"reply");
  assert.equal(x.sends.length,1);
});

test("a slow broker identity check cannot drop a fast first answer",async t=>{
  const x=fixture(t), first=start({provider:"grok",model:"sample-grok"});
  delete first.effort;
  await x.tick(first);
  const original=x.deck.rows, cwd=x.rows[0].cwd;
  let checks=0;
  x.deck.rows=async()=>{
    checks++;
    await new Promise(resolve=>setTimeout(resolve,5350));
    return x.rows;
  };
  assert.equal(await toolReply(cwd,first.id,"one slow check"),"queued");
  assert.equal(checks,1);
  x.deck.rows=original;
  await x.tick();await x.tick();
  assert.deepEqual(x.published.filter(p=>p.status==="reply").map(p=>p.text),["one slow check"]);
  assert.equal(x.sends.length,1);
  assert.equal(x.launches.length,1);
});

for (const provider of ["antigravity","grok"]) {
  test(provider+" receives and steers a task with reply-only MCP while the resident is held",async t=>{
    const x=fixture(t), first=start({provider});
    if (provider==="grok") {first.model="sample-grok";delete first.effort;}
    await x.tick(first);
    assert.equal(x.sends.length,1);
    assert.match(x.sends[0][1],/reply_to_501/);
    assert.doesNotMatch(x.sends[0][1],/node \.\//);
    const cwd=x.rows[0].cwd;
    x.reopen();await x.tick();
    assert.equal(await toolReply(cwd,first.id,"no","worker.start"),"refused");
    assert.equal(await toolReply(cwd,randomUUID(),"wrong request"),"refused");
    assert.equal(await toolReply(cwd,first.id,"ack"),"queued");
    await x.tick();
    assert.equal(x.published.at(-1).text,"ack");
    assert.equal(await toolReply(cwd,first.id,"again"),"refused");
    const next=cmd({action:"message",target:"test",text:"next turn",inReplyTo:first.id});
    await x.tick(next);
    assert.equal(x.launches.length,1);
    assert.equal(x.sends[1][0],x.rows[0].id);
    x.rows[0].generation++;
    assert.equal(await toolReply(cwd,next.id,"wrong generation"),"refused");
    x.rows[0].generation--;
    assert.equal(await toolReply(cwd,next.id,"next answer"),"queued");
    await x.tick();
    assert.equal(x.published.at(-1).text,"next answer");
  });
}

async function reportStop(cwd,input,overrides={}) {
  const script=fileURLToPath(new URL("../../src/providers/relay-reply.ts",import.meta.url));
  const child=spawn(process.execPath,[script,cwd,"--agy-stop"],{cwd,timeout:6000,stdio:"pipe"});
  const exit=once(child,"close");
  let out="";child.stdout.on("data",chunk=>{out+=chunk});
  child.stdin.end(JSON.stringify({hookEventName:"Stop",terminationReason:"NO_TOOL_CALL",fullyIdle:true,
    continuationActive:false,executionNum:0,cwd,lastUserInput:input,...overrides}));
  assert.equal((await exit)[0],0);
  assert.deepEqual(JSON.parse(out),{});
}

for (const lost of [false,true]) test("AGY can stop before send returns, lost send receipt "+lost,async t=>{
  const x=fixture(t), first=start();
  const prompt=x.deck.promptSession;
  x.deck.promptSession=async (...args)=>{
    await prompt(...args);
    if (x.sends.length===1) {
      await reportStop(x.rows[0].cwd,args[1]);
      if (lost) throw new Error("Unconfirmed send");
    }
  };
  await x.tick(first);
  x.advance(4000);
  x.reopen();await x.tick();await x.tick();
  assert.equal(x.launches.length,1);
  assert.equal(x.sends.length,lost?1:2);
  if (!lost) assert.match(x.sends[1][1],/Do not repeat the task/);
});

test("the reply check cannot accept an alias rebound during a broker lookup",async t=>{
  const x=fixture(t), first=start();
  await x.tick(first);
  const session=x.ledger.session.bind(x.ledger);
  x.deck.rows=async()=>{
    x.ledger.session=name=>({...session(name),sessionId:randomUUID()});
    return x.rows;
  };
  assert.equal(await toolReply(x.rows[0].cwd,first.id,"not the selected alias"),"refused");
  assert.equal(x.ledger.get(first.id).events.at(-1).packet.status,"forwarded");
});

test("a verified AGY stop enables a single reply-only turn across relay restarts",async t=>{
  const x=fixture(t), first=start({text:"Review only synthetic fixture XYZ"});
  await x.tick(first);
  const cwd=x.rows[0].cwd, prompt=x.sends[0][1];
  await reportStop(cwd,prompt);
  await x.tick();
  assert.equal(x.sends.length,1);
  x.reopen();x.advance(4000);
  await x.tick();await reportStop(cwd,prompt);
  await x.tick();x.reopen();await x.tick();
  assert.equal(x.launches.length,1);
  assert.equal(x.sends.length,2);
  assert.equal(x.sends[1][0],x.rows[0].id);
  assert.ok(x.sends[1][1].includes(first.id));
  assert.ok(!x.sends[1][1].includes("XYZ"));
  assert.ok(x.sends[1][1].includes("Do not repeat the task"));
  assert.equal(await toolReply(cwd,first.id,"delivered once"),"queued");
  await x.tick();await x.tick();
  assert.deepEqual(x.published.filter(p=>p.status==="reply").map(p=>p.text),["delivered once"]);
});

for (const mode of ["edited","working","cancelled","continued","rebound","controlled","permission","expired","withdrawn","newer","answered","lost"]) {
  test("AGY stop cannot restart work on "+mode,async t=>{
    const x=fixture(t), first=start();
    await x.tick(first);
    const row=x.rows[0],prompt=x.sends[0][1];
    const opts=mode==="working"?{fullyIdle:false}:mode==="cancelled"?{terminationReason:"USER_CANCELED"}:
      mode==="continued"?{executionNum:1,continuationActive:true}:{};
    await reportStop(row.cwd,mode==="edited"?prompt+" altered":prompt,opts);
    if (mode==="rebound") row.generation++;
    if (mode==="controlled") row.attachmentState="controlled";
    if (mode==="permission") row.attentionState="needs-approval";
    if (mode==="withdrawn") x.api.check=async()=>{throw new Error("withdrawn")};
    if (mode==="newer") await x.tick(cmd({action:"message",target:"test",text:"A new task."}));
    if (mode==="answered") assert.equal(await toolReply(row.cwd,first.id,"complete"),"queued");
    let attempts=0;
    if (mode==="lost") x.deck.promptSession=async()=>{attempts++;throw new Error("no reply")};
    x.advance(mode==="expired"?901000:6000);
    await x.tick();x.reopen();await x.tick();await x.tick();
    assert.equal(x.sends.length,mode==="newer"?2:1);
    assert.equal(x.launches.length,1);
    assert.equal(attempts,mode==="lost"?1:0);
  });
}

test("a missing managed reply marker cannot downgrade a new read-only workspace to a shell",async t=>{
  const x=fixture(t), first=start();
  const realStart=x.deck.launchWorker;
  x.deck.launchWorker=async p=>{
    rmSync(join(p.cwd,".501-reply-v1"));
    return realStart(p);
  };
  await x.tick(first);
  assert.equal(x.sends.length,0);
  assert.equal(x.ledger.get(first.id).events.at(-1).packet.status,"rejected");
});

test("the legacy workspace client delivers a quoted answer after restart, then a distinct follow-up",async t=>{
  const x=fixture(t), first=start();
  // Model the launch plan stored before managed reply tools were introduced.
  const register=x.ledger.register.bind(x.ledger);
  x.ledger.register=(p,phase)=>{delete p.replyTool;register(p,phase)};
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

test("501 never types over a human controller or a provider approval",async t=>{
  const x=fixture(t);
  await x.tick(start());
  for (const change of [{attachmentState:"controlled"},{attachmentState:"detached",attentionState:"needs-approval"}]) {
    Object.assign(x.rows[0],change);
    const request=cmd({action:"message",target:"test",text:"follow up"});
    await x.tick(request);
    assert.equal(x.ledger.get(request.id).events.at(-1).packet.status,"rejected");
  }
  assert.equal(x.sends.length,1);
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

async function paired(t,provider="claude") {
  const pair=generateKeyPairSync("ed25519");
  const x=fixture(t,pair);
  const command=start({action:"start-orc",model:{claude:"sonnet",antigravity:"gemini-1-high",grok:"sample-grok"}[provider],provider});
  if(provider==="grok") delete command.effort;
  await x.tick(command);
  const packet=x.published.at(-1);
  assert.equal(packet.status,"approval");
  const approval=JSON.parse(packet.text);
  assert.equal(approval.target,command.target);
  assert.ok(!packet.text.includes(x.root));
  const decide=(quote="yes",now=Date.now())=>signDecision(pair.privateKey,{command,approval,quote},now);
  return {x,command,pair,approval,decide};
}

for(const provider of ["grok","antigravity"]) {
  test(provider+" receives one signed chat approval and answers the initial and follow-up prompts after restart",async t=>{
    const {x,command,pair,approval}=await paired(t,provider);
    assert.equal(approval.sandbox,"read-only");
    assert.equal(x.launches.length,0);
    const file=join(x.root,"fixture.pem");
    writeFileSync(file,pair.privateKey.export({type:"pkcs8",format:"pem"}),{mode:0o600,flag:"wx"});
    const helper=fileURLToPath(new URL("./pilot-dot.mjs",import.meta.url));
    const child=spawn(process.execPath,[helper,"decide",file],{stdio:["pipe","pipe","pipe"],timeout:5000});
    const result=once(child,"close");
    let data="";
    child.stdout.on("data",chunk=>{data+=chunk});
    child.stdin.end(JSON.stringify({command,approval,quote:"Yes!"}));
    assert.equal((await result)[0],0);
    x.reopen();
    const signed=JSON.parse(data);
    await x.tick(signed);
    assert.equal(x.launches.length,1,JSON.stringify(x.published));
    assert.equal(x.launches[0].model,command.model);
    assert.equal(x.launches[0].effort,command.effort);
    const row=x.rows[0];
    await x.tick();
    assert.equal(x.sends.length,1);
    assert.equal(await toolReply(row.cwd,command.id,"first response"),"queued");
    await x.tick();
    x.reopen();
    const followup=cmd({action:"message",target:command.target,inReplyTo:command.id,text:"Next instruction"});
    await x.tick(followup);
    assert.equal(await toolReply(row.cwd,followup.id,"second response"),"queued");
    await x.tick();
    x.reopen();
    await x.tick();
    assert.equal(x.launches.length,1);
    assert.deepEqual(x.sends.map(s=>s[0]),[row.id,row.id]);
    assert.deepEqual(x.published.filter(p=>p.status==="reply").map(p=>p.text),["first response","second response"]);
  });
}
test("paired Dot approval survives reload, launches once, and steers the same Orc",async t=>{
  const {x,command,decide}=await paired(t);
  assert.equal(x.launches.length,0);
  x.reopen();
  const decision=decide("YES.");
  await x.tick(decision);
  assert.equal(x.launches.length,1,JSON.stringify(x.published));
  assert.equal(x.ledger.get(decision.id).events.at(-1).packet.status,"completed");
  await x.tick();
  assert.equal(x.sends.length,1);
  const target=x.ledger.session(command.target).sessionId;
  assert.equal(x.sends[0][0],target);
  x.reopen();
  await x.tick(decide());
  await x.tick(cmd({action:"message",target:command.target,text:"A new instruction",inReplyTo:command.id}));
  assert.equal(x.launches.length,1);
  assert.deepEqual(x.sends.map(s=>s[0]),[target,target]);
});

for (const mode of ["wrong-key","quote","request","challenge","revoked","declined","expired","withdrawn","disabled","altered-plan","altered-policy","altered-issue","altered-expiry","lost"]) {
  test("paired Dot refuses or fences "+mode+" without duplicate dispatch",async t=>{
    const {x,command,pair,approval,decide}=await paired(t);
    if(mode==="altered-policy") {
      approval.sandbox="read-only";
      assert.throws(()=>decide("yes"));
      approval.sandbox="workspace-write";
      approval.approvalMode="prompt";
      assert.throws(()=>decide("yes"));
      await x.tick();
      x.reopen();
      await x.tick();
      assert.equal(x.launches.length,0);
      assert.equal(x.sends.length,0);
      return;
    }
    if(mode==="altered-issue") approval.issue++;
    if(mode==="altered-expiry") approval.expiresAt-=60_000;
    const d=decide(mode==="declined"?"no":"yes");
    if(mode==="wrong-key") d.signature="A".repeat(86);
    if(mode==="quote") d.quote="no";
    if(mode==="request") d.requestId=randomUUID();
    if(mode==="challenge") d.challenge="0".repeat(64);
    if(mode==="revoked") x.config.direct.dot.publicKey=generateKeyPairSync("ed25519").publicKey.export({type:"spki",format:"der"}).toString("base64url");
    if(mode==="expired") x.advance(125000);
    if(mode==="withdrawn") x.api.check=async issue=>{if(issue.number===1) throw Error("Withdrawn")};
    if(mode==="disabled") pair.enabled=false;
    if(mode==="altered-plan") {
      assert.throws(()=>signDecision(pair.privateKey,{approval,command:{...command,text:"changed"},quote:"yes"}));
      x.config.repoId++;
    }
    if(mode==="lost") pair.lost=true;
    await x.tick(d);
    await x.tick();
    x.reopen();
    await x.tick();
    assert.equal(x.launches.length,mode==="lost"?1:0);
    assert.equal(x.sends.length,0);
    if(mode==="declined") {
      await x.tick(decide());
      assert.equal(x.launches.length,0);
    }
  });
}

async function operator(t,provider="claude") {
  const x=fixture(t);
  const model={claude:"sonnet",cursor:"grok-1-high",antigravity:"gemini-1-high",grok:"sample-grok"}[provider];
  const request=start({action:"start-orc",model,provider});
  if (provider==="cursor" || provider==="grok") delete request.effort;
  const calls=[];
  await x.tick(request);
  const context={...x,id:request.id,ask:async()=>"yes",enabled:async()=>true,
    create:async params=>{
      calls.push(params);
      const id=randomUUID();
      x.rows.push({...params,kind:"orchestrator",id,name:"Fleet Orc",generation:1,executionState:"active",
        orchestratorScope:"fleet",sandbox:provider==="claude"?"workspace-write":"read-only"});
      return {...x.rows.at(-1)};
    }};
  return {x,context,calls,request};
}

test("operator confirms the displayed brief once and the alias follows the verified new Fleet Orc",async t=>{
  const {x,context,calls,request}=await operator(t);
  assert.equal(await review({...context,ask:async shown=>{
    assert.equal(shown.brief,request.text);assert.equal(shown.id,request.id);
    assert.equal(shown.provider,"claude");return "YES";
  }}),"ready");
  assert.deepEqual(calls,[{scope:"fleet",projectRoot:null,cwd:join(x.root,request.id),provider:"claude",model:"sonnet",effort:"high",approvalMode:"auto"}]);
  assert.equal(x.sends.length,0);
  await x.tick();
  assert.equal(x.ledger.session("test").sessionId,x.rows[0].id);
  assert.equal(x.sends[0][0],x.rows[0].id);
  await assert.rejects(review(context));
  await x.tick(cmd({action:"message",target:"test",text:"Follow up"}));
  assert.equal(x.sends[1][0],x.rows[0].id);
  assert.equal(calls.length,1);
});
for (const provider of ["cursor","antigravity","grok"]) {
  test(provider+" Fleet Orc hands off one brief and receives an answer after the approver exits",async t=>{
    const {x,context,calls,request}=await operator(t,provider);
    assert.equal(describe(x.settings,{provider}).orcSandbox,"read-only");
    assert.equal(await review(context),"ready");
    assert.equal(calls[0].approvalMode,"prompt");assert.equal(x.sends.length,0);
    x.reopen();await x.tick();await x.tick();
    assert.equal(x.sends.length,1);
    const helper=x.sends[0][1].match(/^node (\.\/501-reply-[a-f0-9]{8}\.mjs) 'ANSWER'$/m)?.[1];
    if (provider==="cursor") {
      assert.ok(helper);
      await promisify(execFile)(process.execPath,[helper,"ready"],{cwd:x.rows[0].cwd,timeout:5000});
    } else {
      assert.match(x.sends[0][1],/reply_to_501/);
      assert.equal(await toolReply(x.rows[0].cwd,request.id,"ready"),"queued");
    }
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
      if (phase==="launch") x.rows[0].approvalMode="prompt";
      return r;
    }});
    if (phase==="handoff") x.rows[0].approvalMode="prompt";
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
