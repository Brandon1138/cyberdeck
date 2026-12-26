import test from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID } from "node:crypto";
import { chmodSync, existsSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { signDecision } from "./pilot-dot.mjs";
import { createRelay } from "./pilot-core.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { describe, loadDirect } from "./pilot-catalog.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { createMaintenance, notStarted, stillRunning } from "./pilot-maintain.mjs";

const resident=randomUUID();
const worker=(data={})=>({id:randomUUID(),kind:"worker",name:"atlas",executionState:"active",exitCode:null,...data});

function fixture(t,{enabled=true,real=false}={}) {
  const root=realpathSync(mkdtempSync("/tmp/501-maintain-"));
  const {publicKey,privateKey}=generateKeyPairSync("ed25519");
  const config={ownerId:17,repoId:1001,armedAt:1,targets:{},cyberdeckPath:join(root,"cyberdeck"),direct:{
    identity:"a".repeat(32),armedAt:10,workspaces:{pilot:root},brokerSocket:join(root,"broker.sock"),...(enabled?{maintenance:true}:{}),
    dot:{publicKey:publicKey.export({type:"spki",format:"der"}).toString("base64url"),armedAt:10}}};
  writeFileSync(join(root,"providers.json"),JSON.stringify([{provider:"codex",models:["code-1"],efforts:["low"],
    approvalModes:["prompt"],source:"provider-query"}]),{mode:0o600});
  const settings=loadDirect(root,config.direct);
  const x={root,config,settings,privateKey,rows:[],issues:[],published:[],calls:[],reports:[],offset:0,closed:new Set(),
    broker:{pid:4242},status:{ownership:"owned",readiness:"ready",
      state:{desired:"enabled",incarnation:3,activeGeneration:2,activeBinding:{sessionId:resident}},
      runtime:{id:resident,generation:2,executionState:"active",exitCode:null}}};
  const clock=()=>Date.now()+x.offset;
  const api={async list(){return x.issues},async check(i){if(x.closed.has(i.number))throw Error("closed")},
    async publish(i,p){x.published.push(p)}};
  const deck={async rows(){return []},async status(){return {}},async capabilities(){return []}};
  const read=async ([a])=>JSON.stringify(a==="strigoi"?x.status:a==="broker"?x.broker:[{id:resident,executionState:"active"},...x.rows]);
  const run=async args=>{
    x.calls.push(args);
    const next=x.reports.shift();
    if (next instanceof Error) throw next;
    return JSON.stringify({requestId:args[3],...await next});
  };
  x.reopen=()=>{
    x.ledger?.close();x.ledger=openLedger(join(root,"state.sqlite"));
    x.maintenance=enabled?createMaintenance({api,ledger:x.ledger,config,clock,...(real?{}:{read,run})}):undefined;
    const direct=createDirect({api,ledger:x.ledger,config,settings,deck,clock,maintenance:x.maintenance,
      reviewDot:async()=>{throw Error("launch review must not run")}});
    x.relay=createRelay({api,ledger:x.ledger,config,deck,direct,clock});
    x.relay.recover();
  };
  x.reopen();
  t.after(()=>{x.ledger.close();rmSync(root,{recursive:true,force:true})});
  x.tick=async body=>{
    if (body) x.issues.push({number:x.issues.length+1,issueId:"node"+x.issues.length,authorId:17,
      title:"501 pilot "+body.id,body:JSON.stringify(body),createdAt:new Date(clock()).toISOString()});
    await x.relay.tick();
    await x.maintenance?.idle();
    await x.relay.flush();
  };
  x.request=(stopOtherSessions=false,extra={})=>({kind:"cyberdeck-pilot-v1",id:randomUUID(),action:"maintain-strigoi",
    approval:"paired",conversationId:randomUUID(),stopOtherSessions,...extra});
  x.last=id=>x.published.filter(p=>p.id===id).at(-1);
  x.sign=(command,quote="yes",approval=JSON.parse(x.last(command.id).text))=>signDecision(privateKey,
    {command,approval,quote,channel:"text",conversationId:command.conversationId},clock());
  return x;
}
const confirmed=(id,...more)=>["strigoi","maintain","--request-id",id,"--confirm-rebuild-and-restart",...more];
const status=id=>["strigoi","maintain","--request-id",id,"--status"];

test("one signed yes runs the fixed command once and reports the result",async t=>{
  const x=fixture(t),c=x.request();
  await x.tick(c);
  const approval=JSON.parse(x.last(c.id).text);
  assert.equal(x.last(c.id).status,"approval");
  assert.deepEqual([approval.operation,approval.keeps,approval.stoppingCount,approval.stopping],["rebuild-and-restart","strigoi",0,[]]);
  assert.equal(x.calls.length,0);
  x.reports.push({outcome:"completed",brokerPid:5});
  const yes=x.sign(c);
  await x.tick(yes);
  assert.deepEqual(x.calls,[confirmed(c.id)]);
  assert.deepEqual(JSON.parse(x.last(yes.id).text),{requestId:c.id,status:"started"});
  assert.equal(x.last(c.id).status,"completed");
  assert.match(x.last(c.id).text,/Strigoi kept its session/);
  // A fresh signature on the consumed request cannot start another restart.
  const again=x.sign(c,"yes",approval);
  await x.tick(again);
  assert.equal(x.last(again.id).status,"rejected");
  assert.equal(x.calls.length,1);
  const lookup={kind:"cyberdeck-pilot-v1",id:randomUUID(),action:"result",requestId:c.id};
  await x.tick(lookup);
  assert.equal(JSON.parse(x.last(lookup.id).text).status,"completed");
});

test("other live sessions are named, and end only by explicit choice",async t=>{
  const x=fixture(t);
  x.rows=[worker(),worker({name:"Fleet\u202e Orc",kind:"orchestrator"}),worker({executionState:"exited",exitCode:0})];
  const strict=x.request();
  await x.tick(strict);
  assert.equal(x.last(strict.id).status,"rejected");
  assert.match(x.last(strict.id).text,/^2 other live session\(s\): worker atlas; Orc Fleet\? Orc\./);
  const c=x.request(true);
  await x.tick(c);
  assert.deepEqual(JSON.parse(x.last(c.id).text).stopping,["worker atlas","Orc Fleet? Orc"]);
  x.rows.pop();x.rows.pop(); // One finishes while the operator decides.
  x.reports.push({outcome:"completed",brokerPid:5});
  await x.tick(x.sign(c));
  assert.deepEqual(x.calls,[confirmed(c.id,"--stop-other-sessions")]);
  assert.match(x.last(c.id).text,/ended with the old broker/);
});

test("anything new since the question stops the restart",async t=>{
  for (const [change,why] of [
    [x=>x.rows.push(worker({name:"late"})),/New since you were asked: worker late/],
    [x=>{x.broker.pid++},/changed after this request/],
    [x=>{x.status.runtime.generation=x.status.state.activeGeneration=3},/changed after this request/],
    [x=>{x.status.state.hold={code:"reconciliation-outcome-unresolved"}},/unresolved hold/],
  ]) {
    const x=fixture(t),c=x.request(true);
    x.rows=[worker()];
    await x.tick(c);
    const yes=x.sign(c);
    change(x);
    await x.tick(yes);
    assert.equal(x.last(c.id).status,"rejected");
    assert.match(x.last(c.id).text,why);
    assert.equal(x.calls.length,0);
  }
});

test("a held or suspended Strigoi is refused before asking",async t=>{
  for (const change of [x=>{x.status.state.hold={code:"reconciliation-outcome-unresolved",detail:"private detail"}},
    x=>{x.status.state.desired="suspended"},x=>{x.status.readiness="held"},x=>{x.status.runtime.id=randomUUID()}]) {
    const x=fixture(t),c=x.request(true);
    change(x);
    await x.tick(c);
    assert.equal(x.last(c.id).status,"rejected");
    assert.match(x.last(c.id).text,/Nothing was restarted/);
    assert.doesNotMatch(x.last(c.id).text,/private detail/);
  }
});

test("no, a forged or altered answer, a closed issue and expiry never restart",async t=>{
  const x=fixture(t);
  const no=x.request();await x.tick(no);await x.tick(x.sign(no,"No."));
  assert.match(x.last(no.id).text,/declined/);

  const c=x.request();await x.tick(c);
  const good=x.sign(c),approval=JSON.parse(x.last(c.id).text);
  for (const bad of [{...good,id:randomUUID()},{...good,quote:"Yes"},{...good,channel:"voice-transcript"},
    {...good,signature:"A".repeat(86)}]) {
    await x.tick(bad);
    assert.equal(x.last(bad.id).status,"rejected");
  }
  assert.throws(()=>x.sign({...c,stopOtherSessions:true}));
  assert.throws(()=>x.sign(c,"yes",{...approval,stoppingCount:1,stopping:["worker atlas"]}));
  // The relay rejects a signature over any plan other than the one it published.
  const altered=x.sign(c,"yes",{...approval,expiresAt:approval.expiresAt-1});
  await x.tick(altered);
  assert.equal(x.last(altered.id).status,"rejected");
  x.closed.add(x.issues.find(i=>i.title.endsWith(c.id)).number);
  await x.tick(good);
  assert.equal(x.last(good.id).status,"rejected");
  x.offset=16*60_000;await x.tick();
  assert.match(x.last(c.id).text,/window expired/);
  assert.equal(x.calls.length,0);
});

test("only one request is open at a time",async t=>{
  const x=fixture(t),a=x.request(),b=x.request();
  await x.tick(a);await x.tick(b);
  assert.match(x.last(b.id).text,new RegExp(a.id));
  await x.tick(x.sign(a,"no"));
  const d=x.request();await x.tick(d);
  assert.equal(x.last(d.id).status,"approval");
});

test("disabled relays and malformed requests never reach Cyberdeck",async t=>{
  const off=fixture(t,{enabled:false}),c=off.request();
  await off.tick(c);
  assert.match(off.last(c.id).text,/not enabled/);
  assert.equal(describe(off.settings,{}).maintenance,undefined);
  const x=fixture(t);
  assert.equal(describe(x.settings,{}).maintenance.action,"maintain-strigoi");
  for (const extra of [{stopOtherSessions:"true"},{approval:undefined},{command:"rm"},{conversationId:"x"}]) {
    const bad=x.request(false,extra);
    await x.tick(bad);
    assert.equal(x.last(bad.id).status,"rejected");
  }
  assert.equal(x.calls.length,0);
  const {dot:_,...unpaired}=x.config.direct;
  assert.throws(()=>loadDirect(x.root,unpaired));
  for (const brokerSocket of [undefined,"","broker.sock"])
    assert.throws(()=>loadDirect(x.root,{...x.config.direct,brokerSocket}),/absolute broker socket/);
});

test("definite failures say which broker is running",async t=>{
  for (const [report,why] of [[{outcome:"aborted",brokerPid:4242,reason:"Isolated native build failed"},/original broker is still running.*build failed/],
    [{outcome:"rolled-back",brokerPid:9},/previous broker was restored/],
    [{outcome:"held",brokerPid:4242,reason:"Preparation refused."},/Not restarted/]]) {
    const x=fixture(t),c=x.request();
    await x.tick(c);x.reports.push(report);await x.tick(x.sign(c));
    assert.equal(x.last(c.id).status,"failed");
    assert.match(x.last(c.id).text,why);
    assert.equal(x.calls.length,1);
  }
});

test("a relay restart reconciles the same request without a second approval",async t=>{
  const x=fixture(t),c=x.request();
  await x.tick(c);
  x.reports.push(Error("relay killed"));
  await x.tick(x.sign(c));
  x.reopen();
  // The detached coordinator is still building. Watching does not use up attempts.
  for (let i=0;i<5;i++) { x.reports.push({outcome:"held",reason:stillRunning});await x.tick();x.offset+=61_000; }
  assert.equal(x.last(c.id).status,"progress");
  x.reports.push({outcome:"completed",brokerPid:5});
  await x.tick();
  assert.equal(x.last(c.id).status,"completed");
  assert.deepEqual(x.calls.slice(1),Array(6).fill(status(c.id)));
});

test("a restart before maintenance began needs a live approval",async t=>{
  const x=fixture(t),c=x.request();
  await x.tick(c);
  x.reports.push(Error("relay killed"));
  await x.tick(x.sign(c));
  x.reopen();x.offset+=3*60_000;
  x.reports.push({outcome:"held",reason:[...notStarted][0]});
  await x.tick();
  assert.match(x.last(c.id).text,/approval expired/);
  assert.deepEqual(x.calls.at(-1),status(c.id));
});

test("a restart before maintenance began rechecks the approved plan",async t=>{
  for (const [change,why] of [
    [x=>x.rows.push(worker({name:"late"})),/New since you were asked: worker late\. Nothing was restarted/],
    [x=>{x.broker.pid++},/changed after this request/],
    [x=>{x.status.runtime.generation=x.status.state.activeGeneration=3},/changed after this request/],
    [x=>{x.status.state.hold={code:"reconciliation-outcome-unresolved"}},/unresolved hold/],
    [x=>{x.broker={}},/status is unavailable/],
  ]) {
    const x=fixture(t),c=x.request(true);
    x.rows=[worker()];
    await x.tick(c);
    x.reports.push(Error("relay killed"));
    await x.tick(x.sign(c));
    x.reopen();
    change(x);
    x.reports.push({outcome:"held",reason:[...notStarted][0]});
    await x.tick();
    assert.equal(x.last(c.id).status,"failed");
    assert.match(x.last(c.id).text,why);
    assert.deepEqual(x.calls.slice(1),[status(c.id)]);
  }
  // An unchanged plan still starts, once, under the same live approval.
  const x=fixture(t),c=x.request(true);
  x.rows=[worker(),worker()];
  await x.tick(c);
  x.reports.push(Error("relay killed"));
  await x.tick(x.sign(c));
  x.reopen();x.rows.pop();
  x.reports.push({outcome:"held",reason:[...notStarted][0]},{outcome:"completed",brokerPid:5});
  await x.tick();
  assert.equal(x.last(c.id).status,"completed");
  assert.deepEqual(x.calls.slice(1),[status(c.id),confirmed(c.id,"--stop-other-sessions")]);
});

test("a started restart is reconciled even when the broker and sessions have changed",async t=>{
  const x=fixture(t),c=x.request();
  await x.tick(c);
  x.reports.push(Error("relay killed"));
  await x.tick(x.sign(c));
  x.reopen();
  x.broker.pid++;x.rows.push(worker({name:"late"}));
  x.reports.push({outcome:"held",reason:"Unexpected serving broker"},{outcome:"completed",brokerPid:5});
  await x.tick();
  assert.equal(x.last(c.id).status,"completed");
  assert.deepEqual(x.calls.slice(1),[status(c.id),confirmed(c.id)]);
});

test("an unresolved outcome stays open, stops retrying and blocks new requests",async t=>{
  const x=fixture(t),c=x.request();
  await x.tick(c);
  const stuck={outcome:"held",reason:"Startup outcome unknown."};
  x.reports.push(stuck,stuck);
  await x.tick(x.sign(c));
  for (let i=0;i<6;i++) { x.offset+=61_000;x.reports=[stuck,stuck,stuck];await x.tick(); }
  assert.equal(x.last(c.id).status,"unknown");
  assert.equal(x.calls.filter(a=>a[4]==="--confirm-rebuild-and-restart").length,3);
  assert.ok(x.calls.every(a=>a[3]===c.id));
  const next=x.request();await x.tick(next);
  assert.match(x.last(next.id).text,new RegExp(c.id));
});

test("the default commands use the configured broker, fixed arguments and a held report despite its exit code",async t=>{
  // An inherited socket must not win over the configured one.
  const inherited=process.env.CYBERDECK_BROKER_SOCKET;
  process.env.CYBERDECK_BROKER_SOCKET="/tmp/501-other-broker.sock";
  t.after(()=>{ if (inherited===undefined) delete process.env.CYBERDECK_BROKER_SOCKET;
    else process.env.CYBERDECK_BROKER_SOCKET=inherited; });
  const x=fixture(t,{real:true}),c=x.request();
  writeFileSync(x.config.cyberdeckPath,`#!${process.execPath}
const fs=require("node:fs"),a=process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(join(x.root,"sockets"))},a.slice(0,2).join(" ")+" "+process.env.CYBERDECK_BROKER_SOCKET+"\\n");
const reads=${JSON.stringify({"strigoi status":x.status,"broker status":x.broker,"list --json":[]})}[a.join(" ")];
if (reads) { console.log(JSON.stringify(reads)); return; }
fs.writeFileSync(${JSON.stringify(join(x.root,"ran"))},JSON.stringify([a,process.pid]));
console.log(JSON.stringify({requestId:a[3],outcome:"held",brokerPid:7,reason:"Preparation refused."}));
process.exitCode=1;
`);
  chmodSync(x.config.cyberdeckPath,0o700);
  await x.tick(c);
  assert.equal(existsSync(join(x.root,"ran")),false);
  await x.tick(x.sign(c));
  assert.deepEqual(JSON.parse(readFileSync(join(x.root,"ran"),"utf8"))[0],confirmed(c.id));
  assert.equal(x.last(c.id).status,"failed");
  const reads=["broker status","list --json","strigoi status"];
  assert.deepEqual(readFileSync(join(x.root,"sockets"),"utf8").trim().split("\n").sort(),
    [...reads,...reads,"strigoi maintain"].sort().map(name=>name+" "+x.config.direct.brokerSocket));
});

test("the coordinator still uses the reasons this relay recognises",()=>{
  const source=["strigoi-maintenance.ts","strigoi-maintenance-local.ts"].map(f=>
    readFileSync(new URL("../../src/cli/"+f,import.meta.url),"utf8")).join("");
  for (const reason of [...notStarted,stillRunning]) assert.ok(source.includes('"'+reason+'"'),reason);
});
