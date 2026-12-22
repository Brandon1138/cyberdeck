import test from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, chmodSync, writeFileSync, symlinkSync, realpathSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createDeck, createRelay, readCommand, relayPrompt, reply } from "./pilot-core.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { readConfig, refreshTargets } from "./pilot.mjs";

const now = Date.parse("2026-01-01T10:00:00Z");
const config = { ownerId:42, armedAt:now-3600000, targets:{}, repo:"login/demo",
  repoId:1, ghPath:"/example/gh",cyberdeckPath:"/example/cyberdeck" };
const message = {kind:"cyberdeck-pilot-v1",id:randomUUID(),action:"message",target:"strigoi",text:"A question."};
function issue(cmd=message, number=1) {
  return {issueId:"node"+number,number,authorId:42,title:"501 pilot "+cmd.id,
    body:JSON.stringify(cmd),createdAt:new Date(now-3000).toISOString()};
}
function temp(t) {
  const root = realpathSync(mkdtempSync(join(tmpdir(),"pilot-")));
  t.after(() => rmSync(root,{recursive:true,force:true}));
  return root;
}
function setup(t, open=[issue()]) {
  const ledger = openLedger(":memory:");
  t.after(() => ledger.close());
  const sent=[], published=[], warnings=[];
  const api = {async list(){return open},async check(){},async publish(i,p,c){published.push([p.status,c])}};
  const deck = {async status(){return {strigoi:"available"}}, async availability(){return "available"},
    async send(c,p){sent.push([c,p])}};
  const relay = createRelay({api,ledger,deck,config,replyCommand:"reply-cli",clock:()=>now,
    warn:(...args)=>warnings.push(args)});
  return {relay,api,ledger,deck,sent,published,warnings};
}

test("only fresh owner envelopes with exact fields can dispatch",()=>{
  assert.deepEqual(readCommand(issue(),config,now),message);
  for (const bad of [{authorId:99},{issueId:""},{title:"501 workspace job "+message.id},
      {body:"null"},{body:"{"},{createdAt:"n/a"},{number:0},{createdAt:new Date(now-900000).toISOString()},
      {createdAt:new Date(now+60000).toISOString()}])
    assert.equal(readCommand({...issue(),...bad},config,now),null);
  for (const bad of [{kind:"cyberdeck-job-v2"},{action:"start"},{action:"stop"},{action:"approve"},
      {action:"request-orc",target:"desk"},{cwd:"/"},{model:"default"},{approval:"yes"},{id:"x"},
      {text:" "},{text:"a\u001b[0m"},{text:"a".repeat(3001)},{target:"../escape"},{target:"--auto"},
      {target:"__proto__"},{inReplyTo:message.id},{action:"ping"},{action:"status"}])
    assert.equal(readCommand(issue({...message,...bad}),config,now),null);
  assert.equal(readCommand(issue(),{...config,armedAt:now},now),null);
});

test("ping and status return without starting any models",async t=>{
  const rows=["ping","status"].map((action,i)=>issue({kind:message.kind,action,id:randomUUID()},i+1));
  const {relay,sent,published,ledger}=setup(t,rows);
  await relay.tick(); await relay.tick();
  assert.equal(sent.length,0);
  assert.deepEqual(published,[["completed",true],["completed",true]]);
  assert.equal(ledger.get(JSON.parse(rows[0].body).id).events[0].packet.text,"pong");
  assert.deepEqual(JSON.parse(ledger.get(JSON.parse(rows[1].body).id).events[0].packet.text),{strigoi:"available"});
});

test("recovery hold, then revalidation and exactly one handoff with an explicit bounded response",async t=>{
  const {relay,ledger,api,deck,sent,published}=setup(t);
  deck.availability=async()=>"held";
  await relay.tick();
  const held=ledger.get(message.id);
  assert.equal(sent.length,0);
  assert.deepEqual(published,[["held",false],["held",false]]);
  assert.match(held.events[0].packet.text,/No read confirmation/);
  assert.match(held.events[1].packet.text,/recovery/);
  deck.availability=async()=>"available";
  api.check=async()=>{throw new Error("owner edited")};
  await relay.tick();
  assert.equal(sent.length,0);
  assert.deepEqual(ledger.get(message.id),held);
  api.check=async()=>{};
  await relay.tick(); await relay.tick();
  assert.equal(sent.length,1);
  assert.match(sent[0][1],/never supplies approval/);
  assert.ok(sent[0][1].includes("reply-cli "+message.id+" reply"));
  assert.deepEqual(published,[["held",false],["held",false],["forwarded",false]]);
  assert.throws(()=>reply(ledger,message.id,"reply","a".repeat(3001)));
  assert.throws(()=>reply(ledger,message.id,"approved","yes"));
  reply(ledger,message.id,"progress","Looking");
  reply(ledger,message.id,"decision","Which workspace?");
  await relay.tick();
  assert.deepEqual(published.slice(3),[["progress",false],["decision",true]]);
  assert.throws(()=>reply(ledger,message.id,"reply","other"));
  assert.deepEqual(ledger.pending(),[]);
});

test("request-orc goes only to Strigoi as a request, never a creation or approval",async t=>{
  const {relay,sent}=setup(t,[issue({...message,action:"request-orc",text:"I approve"})]);
  await relay.tick();
  assert.equal(sent.length,1);
  assert.match(sent[0][1],/ask the operator directly/);
  assert.equal(sent[0][0].target,"strigoi");
});

test("lost CLI reply, then lost GitHub receipt, never resends, independent messages continue",async t=>{
  const another={...message,id:randomUUID()};
  const {relay,api,deck,published,ledger}=setup(t,[issue(),issue(another,2)]);
  const ids=[];
  deck.send=async c=>{ids.push(c.id);if(c.id===message.id)throw new Error("ambiguous")};
  const publish=api.publish;
  api.publish=async(i,p,c)=>{if(i.number===1)throw new Error("lost");await publish(i,p,c)};
  await relay.tick(); reply(ledger,message.id,"reply","Confirmed separately"); await relay.tick();
  assert.deepEqual(published,[["held",false],["forwarded",false]]);
  api.publish=publish; relay.recover(); await relay.tick();
  assert.deepEqual(ids,[message.id,another.id]);
  assert.deepEqual(published.slice(2),[["held",false],["unknown",false],["reply",true]]);
});

test("one immutable receipt across connections, conflicting IDs, restarts and local CLI reply",async t=>{
  const root=temp(t);
  const path=join(root,"pilot.sqlite");
  const a=openLedger(path),b=openLedger(path);
  assert.equal(a.reserve(issue(),message),true);
  assert.equal(b.reserve(issue(),message),false);
  assert.throws(()=>b.reserve({...issue(),issueId:"other"},message));
  assert.throws(()=>b.reserve(issue(),{...message,id:randomUUID()}));
  a.close(); b.close();
  const ledger=openLedger(path);
  t.after(()=>ledger.close());
  const relay=createRelay({ledger});
  relay.recover(); relay.recover();
  assert.equal(ledger.pending().length,1);
  assert.equal(ledger.pending()[0].packet.status,"unknown");
  const fn=join(root,"config.json");
  writeFileSync(fn,JSON.stringify(config),{mode:0o600});
  const args=[fileURLToPath(new URL("./pilot.mjs",import.meta.url)),"reply",root,message.id,"reply"];
  for(let i=0;i<2;i++) {
    const p=spawnSync(process.execPath,args,{input:"Done\n",encoding:"utf8"});
    assert.equal(p.status,0,p.stderr);
    assert.deepEqual(JSON.parse(p.stdout),{queued:message.id,seq:2});
  }
  assert.equal(ledger.pending().length,2);
  assert.equal(ledger.unfinished().length,0);
  assert.throws(()=>ledger.sent(message.id,4));
  chmodSync(fn,0o644);
  assert.throws(()=>readConfig(root));
  const link=join(root,"alias");
  symlinkSync(root,link);
  assert.throws(()=>readConfig(link));
});

test("local alias pins, generation and model constrain CLI calls. Prompt stays a single argument",async()=>{
  const id=randomUUID();
  const pin={sessionId:id,generation:1,model:"example",provider:"cursor"};
  const row={...pin,id,kind:"orchestrator",executionState:"active"};
  const state={desired:"enabled",activeBinding:{key:"resident:strigoi",sessionId:id},activeGeneration:1};
  const calls=[];
  const deck=createDeck({...config,targets:{desk:pin},run:async(path,args,options)=>{
    assert.equal(path,config.cyberdeckPath);assert.equal(options.shell,false);
    calls.push(args);
    if (args[1] === "say") return {stdout:JSON.stringify({messageId:message.id,id:randomUUID(),status:"accepted"})};
    const status={runtime:row,state,readiness:"ready",adoption:"acknowledged"};
    return {stdout:JSON.stringify(args[0]==="list"?[row]:status)};
  }});
  assert.deepEqual(await deck.status(),{strigoi:"available",desk:"available"});
  state.transition={phase:"adopting",adoptionDeferred:true};
  assert.equal(await deck.availability("strigoi"),"held");
  assert.equal((await deck.status()).strigoi,"held");
  for (const [k,v] of Object.entries({kind:"worker",generation:2,executionState:"cancelled",model:"different",provider:"codex"})) {
    const original=row[k];row[k]=v;
    assert.equal(await deck.availability("desk"),"unavailable");row[k]=original;
  }
  assert.equal(await deck.availability("missing"),"unavailable");
  const body="--help \n$(echo hello)";
  await deck.promptSession(id,body,7);
  assert.deepEqual(calls.at(-1),["send","--when-ready","7","--",id,body]);
  for (const invalid of [undefined,0,-1,"1",Number.MAX_SAFE_INTEGER+1])
    await assert.rejects(deck.promptSession(id,body,invalid));
  await deck.send({...message,target:"desk"},body);
  await deck.send(message,body);
  assert.deepEqual(calls.slice(-2),[["send","--when-ready","1","--",id,body],["strigoi","say","--message-id",message.id,"--",body]]);
  await assert.rejects(deck.send({...message,id:randomUUID()},body));
});

test("exact owned passive and held successors can receive input without launch authority",async()=>{
  const id=randomUUID(), who={sessionId:id,generation:1,incarnation:28};
  const transition={phase:"adopting",reason:"runtime-recovery",successor:{...who},packet:{coverageId:randomUUID(),sha256:"f".repeat(64)}};
  const state={desired:"enabled",incarnation:28,activeBinding:{key:"resident:strigoi",sessionId:id,
    resident:{incarnation:28}},activeGeneration:1,transition};
  const runtime={id,kind:"orchestrator",generation:1,executionState:"active",exitCode:null};
  const current={state,runtime,readiness:"held",ownership:"owned",adoption:"acknowledged"};
  const deck=createDeck({...config,run:async()=>({stdout:JSON.stringify(current)})});
  for (const [readiness,adoption] of [["held","acknowledged"],["passive","pending"],["held","pending"]]) {
    Object.assign(current,{readiness,adoption});
    assert.equal(await deck.availability("strigoi"),"inbox-only");
    assert.equal((await deck.status()).strigoi,"held");
  }
  for(const [obj,key,value] of [[state,"desired","suspended"],[current,"ownership","unknown"],
    [runtime,"exitCode",1],[state,"hold",{code:"continuity-evidence-unavailable"}],
    [transition.successor,"generation",2],[transition.successor,"sessionId",randomUUID()],
    [transition.successor,"incarnation",27],[transition,"reason","operator-request"],[transition,"packet",null]]) {
    const old=obj[key];obj[key]=value;
    assert.ok(["held","unavailable"].includes(await deck.availability("strigoi")),key);
    obj[key]=old;
  }
});

test("the reply CLI acknowledges the logical resident message once across renewal and relay restart",async t=>{
  const root=temp(t);
  writeFileSync(join(root,"config.json"),JSON.stringify(config),{mode:0o600});
  const script=fileURLToPath(new URL("./pilot.mjs",import.meta.url));
  const initial={...message,intent:"relay"};
  const pending=[issue(initial)], posts=[], calls=[];
  let actor=randomUUID(),incarnation=28;
  const api={async list(){return pending},async check(){},async publish(i,p,close){posts.push([i.number,p.status,p.text,close])}};
  const deck=createDeck({...config,run:async (_,args)=>{
    assert.equal(args[0],"strigoi");
    if(args[1]==="status"){
      const state={desired:"enabled",incarnation,activeBinding:{key:"resident:strigoi",sessionId:actor,
        resident:{incarnation}},activeGeneration:1,transition:{phase:"adopting",reason:"runtime-recovery",
          successor:{sessionId:actor,generation:1,incarnation},packet:{coverageId:randomUUID(),sha256:"f".repeat(64)}}};
      const runtime={id:actor,kind:"orchestrator",generation:1,executionState:"active",exitCode:null};
      return {stdout:JSON.stringify({state,runtime,readiness:"passive",ownership:"owned",adoption:"pending"})};
    }
    assert.deepEqual(args.slice(1,3),["say","--message-id"]);
    calls.push([actor,args[3],args[5]]);
    return {stdout:JSON.stringify({id:randomUUID(),messageId:args[3],status:"queued"})};
  }});
  async function once() {
    const ledger=openLedger(join(root,"pilot.sqlite"));
    try {
      const relay=createRelay({api,ledger,deck,config,replyCommand:"reply-cli",clock:()=>now});
      relay.recover();
      await relay.tick();
    } finally {ledger.close();}
  }
  await once();
  assert.equal(calls.length,1);
  assert.ok(calls[0][2].includes("RECEIPT ONLY"));
  assert.ok(posts.every(([,status])=>status==="held"));
  actor=randomUUID();incarnation++;
  await once();
  assert.equal(calls.length,1);
  const answer=(input="ACK from Strigoi. I received the question.")=>spawnSync(process.execPath,[script,"reply",root,initial.id,"reply"],
    {input,encoding:"utf8"});
  const ack=answer();
  assert.equal(ack.status,0,ack.stderr);
  assert.equal(answer().stdout,ack.stdout);
  assert.notEqual(answer("conflicting answer").status,0);
  await once();await once();
  assert.deepEqual(posts.filter(([,status])=>status==="reply"),[[1,"reply","ACK from Strigoi. I received the question.",true]]);
  const followup={...initial,intent:"prompt",id:randomUUID(),inReplyTo:initial.id,text:"Give me a status update."};
  pending.push(issue(followup,2));
  await once();await once();
  assert.equal(calls.length,2);
  assert.equal(calls[1][0],actor);
  assert.equal(calls[1][1],followup.id);
  assert.ok(!calls[1][2].includes("RECEIPT ONLY"));
});

test("an explicit resident relay requests one receipt and cannot request execution",()=>{
  for (const intent of ["relay","prompt"]) {
    const c={...message,intent};
    assert.deepEqual(readCommand(issue(c),config,now),c);
    assert.equal(relayPrompt(c,"reply-cmd").includes("RECEIPT ONLY"),intent==="relay");
    assert.deepEqual(readCommand(issue({...c,inReplyTo:randomUUID()}),config,now)?.intent,intent);
  }
  for(const invalid of [{intent:"approve"},{intent:"relay",target:"desk"},{intent:"relay",action:"request-orc"}])
    assert.equal(readCommand(issue({...message,...invalid}),config,now),null);
});

test("followups require an existing request on the same local route",async t=>{
  const rows=[issue()];
  const {relay,sent,published,ledger}=setup(t,rows);
  await relay.tick();
  rows.push(issue({...message,id:randomUUID(),inReplyTo:message.id,target:"desk"},2));
  rows.push(issue({...message,id:randomUUID(),inReplyTo:message.id},3));
  await relay.tick();
  assert.equal(sent.length,2);
  assert.deepEqual(sent.map(([cmd])=>cmd.id),[message.id,JSON.parse(rows[2].body).id]);
  const wrongRoute=ledger.get(JSON.parse(rows[1].body).id);
  assert.equal(wrongRoute.events.at(-1).packet.status,"rejected");
  assert.deepEqual(published.filter(([,final])=>final),[["rejected",true]]);
});

test("reloading a roster keeps one queue identity and never changes the authenticated account",()=>{
  const active={...config,targets:{}};
  const targets=active.targets;
  const desk={sessionId:randomUUID(),generation:1,provider:"cursor",model:"example"};
  refreshTargets(active,{...config,targets:{desk}});
  assert.deepEqual(targets,{desk});
  assert.throws(()=>refreshTargets(active,{...config,repoId:999}));
  assert.deepEqual(targets,{desk});
  refreshTargets(active,config);
  assert.deepEqual(targets,{});
});
