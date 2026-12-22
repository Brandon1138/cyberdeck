// Repository-only integration tests. No daemon, CLI, real socket, GitHub or
// provider process. Exercise the actual JSONL server, manager and registry.
import test from "node:test";
import assert from "node:assert/strict";
import { randomUUID, generateKeyPairSync } from "node:crypto";
import { mkdtempSync, realpathSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { duplexPair } from "node:stream";
import { EventEmitter } from "node:events";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { register } from "tsx/esm/api";
import { createDeck, createRelay, readCommand } from "./pilot-core.mjs";
import { loadDirect } from "./pilot-catalog.mjs";
import { pilotDirect, readConfig } from "./pilot.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { signDecision, launchProtocol, keyId } from "./pilot-dot.mjs";
import { review } from "./pilot-orc.mjs";
import { brokerDeck } from "./pilot-broker.mjs";

const unregister=register();
const {BrokerServer}=await import("../../src/broker/server.ts");
const {SessionRegistry}=await import("../../src/broker/session-registry.ts");
const {OrchestratorManager}=await import("../../src/orchestration/orchestrator-manager.ts");
const {WorkerTurnObservationAdapter}=await import("../../src/runtime/worker-turn-observation-adapter.ts");
const {BrokerRuntimeConfigSchema}=await import("../../src/config.ts");
const {claudePermissionArgs}=await import("../../src/providers/claude/permissions.ts");
await unregister();

const command=data=>({kind:"cyberdeck-pilot-v1",id:randomUUID(),...data});
const launch=(action="start-worker",props={})=>command({action,target:"desk",workspace:"scratch",
  provider:"claude",model:"sonnet",effort:"high",text:"Return only the requested fixture answer.",...props});

async function fixture(t) {
  const root=realpathSync(mkdtempSync(join(tmpdir(),"pilot-")));
  const key=generateKeyPairSync("ed25519");
  const socketPath=join(root,"broker.sock"), db=join(root,"pilot.sqlite");
  let now=Date.now();
  const clock=()=>now;
  const local={repo:"fixture/demo",repoId:15,ownerId:25,targets:{},armedAt:now-1000,
    ghPath:join(root,"no-gh"),cyberdeckPath:join(root,"no-cli"),
    direct:{armedAt:now-1000,brokerSocket:socketPath,identity:"a".repeat(32),workspaces:{scratch:root},
      dot:{armedAt:now-1000,publicKey:key.publicKey.export({format:"der",type:"spki"}).toString("base64url")}}};
  const catalog=[{provider:"claude",models:["sonnet","haiku"],efforts:["high","low"],approvalModes:["auto"],
    source:"fallback-catalog"}];
  const save=(file,data)=>writeFileSync(join(root,file),JSON.stringify(data),{mode:0o600});
  save("config.json",local);save("providers.json",catalog);
  const config=readConfig(root),settings=loadDirect(root,config.direct);
  const frames=[], launches=[], prompts=[], issues=[], published=[], warnings=[], cli=[];
  const primary={key:"fleet",sessionId:randomUUID(),grant:{capabilities:["orchestrator.create"]}};
  const bindings=new Map([["fleet",primary]]);
  const controls={mode:0o600};
  const registry=new SessionRegistry({
    config:BrokerRuntimeConfigSchema.parse({}),workerTurnObservation:new WorkerTurnObservationAdapter(),
    adapters:{claude:{id:"claude",buildLaunchSpec(row,initial) {
      assert.equal(initial,undefined);
      if (controls.failStart) throw controls.failStart;
      return {executable:"synthetic",args:claudePermissionArgs(row.sandbox,row.approvalMode),cwd:row.cwd,env:{}};
    }}},
    sessionRuntimeFactory(spec) {
      launches.push(spec);
      return {pid:100+launches.length,snapshot:()=>Buffer.from(""),write:data=>prompts.push(data.toString()),
        onExit:()=>()=>{},onOutput:()=>()=>{},resize(){},kill(){}};
    },
    journal:{append:async()=>{}},validateCwd:async cwd=>assert.equal(cwd.startsWith(root+"/"),true),
  });
  const orchestrators=new OrchestratorManager(registry,{
    get:async k=>bindings.get(k),put:async row=>bindings.set(row.key,row),
  });
  const server=new BrokerServer({registry,orchestrators,socketPath});
  const deck=createDeck({...config,run:async(_,args)=>{cli.push(args);throw Error("CLI forbidden")}},{
    stat:path=>({uid:process.getuid(),mode:controls.mode,isSocket:()=>path===socketPath}),
    connect:path=>{
      assert.equal(path,socketPath);
      const [client,peer]=duplexPair();
      let frame;
      peer.on("data",chunk=>{frame=JSON.parse(chunk);frames.push(frame)});
      // Retain the broker's own decoder, routing and response encoder.
      // Only the OS listener is replaced with an isolated stream pair.
      const write=peer.write.bind(peer);
      peer.write=chunk=>{
        const reply=JSON.parse(chunk);
        if (controls.drop===frame.method || controls.dropOnce?.(frame)) {client.emit("end");return true}
        controls.onReply?.(frame,reply);
        const encoded=JSON.stringify(reply)+"\n";
        write(encoded.slice(0,5));return write(encoded.slice(5));
      };
      client.on("close",()=>peer.destroy());
      server.server.emit("connection",peer);
      queueMicrotask(()=>client.emit("connect"));
      return client;
    },
  });
  const api={
    list:async()=>issues,
    check:async issue=>{
      assert.deepEqual(issue,issues[issue.number-1]);
      if (controls.withdraw===issue.number) throw Error("Withdrawn");
    },
    publish:async(_,packet)=>published.push(packet),
  };
  let ledger,relay,direct;
  const warn=(...args)=>warnings.push(args);
  async function reopen(reload=false) {
    direct?.close();ledger?.close();
    ledger=openLedger(db);
    const active=reload?readConfig(root):config;
    direct=await pilotDirect({api,config:active,settings:reload?loadDirect(root,active.direct):settings,
      root,deck,ledger,clock,warn});
    relay=createRelay({api,config:active,direct,deck,ledger,clock,warn});
    relay.recover();
  }
  t.after(async()=>{
    direct?.close();ledger?.close();
    await server.close();
    rmSync(root,{recursive:true,force:true});
    assert.deepEqual(cli,[]);
  });
  await reopen();
  function envelope(c) {
    return {number:issues.length+1,issueId:randomUUID(),authorId:25,title:"501 pilot "+c.id,
      body:JSON.stringify(c),createdAt:new Date(now).toISOString()};
  }
  const packet=id=>ledger.get(id)?.events.at(-1)?.packet;
  async function tick(c) {
    if (c) issues.push(envelope(c));
    await relay.tick();
    return c ? packet(c.id) : undefined;
  }
  async function stage(action="start-worker",selection={}) {
    const request=launch(action,{...selection,approval:"paired",conversationId:randomUUID()});
    const first=await tick(request);
    assert.equal(first.status,"approval");
    assert.deepEqual(launches,[]);
    const approval=JSON.parse(first.text);
    const input={command:request,approval,quote:"Yes!",conversationId:request.conversationId,channel:"text"};
    return {request,approval,input,decide:(overrides={})=>signDecision(key.privateKey,{...input,...overrides},now)};
  }
  // Simulate process loss after a signed decision commits the launch but
  // before the relay gets its opportunity to deliver the approved brief.
  async function approveOnly(decision) {
    const decisionIssue=envelope(decision);
    issues.push(decisionIssue);
    await review({api,ledger,settings,config,deck,clock,id:decision.requestId,decision,decisionIssue,
      enabled:deck.peerEnabled,create:deck.createOrc});
    issues.pop();
  }
  function answer(id,text) {
    const path=join(launches[0].cwd,"501-reply-"+id+".txt");
    writeFileSync(path,text,{flag:"wx",mode:0o600});utimesSync(path,1000,1000);
  }
  function consent(id) {
    const reader=new DatabaseSync(db,{readOnly:true});
    try {return JSON.parse(reader.prepare("SELECT approval FROM pilot_sessions WHERE request=?").get(id).approval)}
    finally {reader.close()}
  }
  return {stage,approveOnly,primary,bindings,deck,config,settings,api,registry,clock,advance:ms=>{now+=ms},frames,launches,prompts,issues,
    published,warnings,tick,reopen,answer,packet,controls,consent,envelope,key,local,save,root,
    receipt:id=>ledger.receiptByRequest(id),get ledger(){return ledger},get relay(){return relay}};
}

test("a slow Fleet status read can finish after ten seconds without a second request",async t=>{
  t.mock.timers.enable({apis:["setTimeout"]});
  let probes=0;
  const deck=brokerDeck("/fixture/broker.sock",{
    stat:()=>({uid:process.getuid(),mode:0o600,isSocket:()=>true}),
    connect:()=>{
      const client=new EventEmitter();
      client.destroy=()=>client.removeAllListeners();
      client.write=raw=>{
        probes++;
        const {id,method,params}=JSON.parse(raw);
        assert.equal(method,"orchestrator.peerCreate");
        assert.deepEqual(params,{cwd:"/fixture/work",scope:"fleet"});
        const result={key:"fleet",configured:true,enabled:true,sessionId:randomUUID()};
        setTimeout(()=>client.emit("data",Buffer.from(JSON.stringify({type:"response",id,ok:true,result})+"\n")),16_000);
      };
      queueMicrotask(()=>client.emit("connect"));
      return client;
    },
  });
  const pending=deck.peerEnabled("/fixture/work");
  await Promise.resolve();
  t.mock.timers.tick(10_001);
  await Promise.resolve();await Promise.resolve();
  assert.equal(probes,1);
  t.mock.timers.tick(6_000);
  assert.equal(await pending,true);
});

test("a paired approval reaches guarded submit before a slow queue publish can exhaust its lifetime",async t=>{
  const x=await fixture(t),{request,decide}=await x.stage("start-orc"),decision=decide();
  x.advance(108_000);
  const publish=x.api.publish;
  x.api.publish=async (issue,packet,close)=>{
    if (packet.id===request.id && packet.status==="ready") x.advance(15_000);
    return publish(issue,packet,close);
  };
  await x.tick(decision);
  assert.ok(x.clock()>decision.expiresAt);
  assert.equal(x.packet(request.id).status,"forwarded");
  assert.equal(x.prompts.length,1);
  await x.reopen();await x.tick();
  assert.equal(x.prompts.length,1);
});

for (const boundary of [1,2,3]) {
  test("a lost Fleet status reply at boundary "+boundary+" is read again without replaying the launch or brief",async t=>{
    const x=await fixture(t),{request,decide}=await x.stage("start-orc");
    let queries=0;
    x.controls.dropOnce=frame=>frame.method==="orchestrator.peerCreate" && ++queries===boundary;
    const decision=decide();
    x.advance(65_000);
    await x.tick(decision);
    assert.equal(x.packet(request.id).status,"forwarded");
    await x.reopen();await x.tick(decision);
    assert.equal(queries,4);
    assert.equal(x.launches.length,1);
    assert.equal(x.prompts.length,1);
    assert.ok(x.frames.filter(f=>f.method==="orchestrator.peerCreate").every(f=>!("enabled" in f.params)));
  });
}

for (const failure of ["unavailable","expired","revoked","malformed","withdrawn"]) {
  test("Fleet status at first submit fails closed on "+failure,async t=>{
    const x=await fixture(t),{request,decide}=await x.stage("start-orc");
    let queries=0;
    x.controls.dropOnce=f=>{
      if (f.method!=="orchestrator.peerCreate" || ++queries<3) return false;
      if (failure==="expired") x.advance(120_000);
      if (failure==="revoked") x.primary.grant.capabilities=[];
      if (failure==="withdrawn") x.controls.withdraw=1;
      return failure==="unavailable" || (failure!=="malformed" && queries===3);
    };
    x.controls.onReply=(frame,reply)=>{
      if(failure==="malformed" && frame.method==="orchestrator.peerCreate" && queries===3) reply.result={enabled:true};
    };
    await x.tick(decide());await x.reopen();await x.tick();
    // A withdrawn issue and a failed issue read both leave the verification unknown.
    assert.equal(x.packet(request.id).status,failure==="withdrawn"?"unknown":"rejected");
    assert.equal(queries,failure==="malformed"?3:4);
    assert.equal(x.launches.length,1);
    assert.ok(!x.frames.some(f=>f.method==="session.submit"));
    assert.equal(x.prompts.length,0);
    if (failure==="unavailable") assert.match(x.packet(request.id).text,/peerCreate.*response/);
    if (failure==="malformed") assert.match(x.packet(request.id).text,/peerCreate.*protocol/);
    if (failure==="withdrawn") assert.match(x.packet(request.id).text,/request.*revalidated/i);
  });
}

test("Haiku Low signed peer keeps native Auto and one verified binding through reply",async t=>{
  const x=await fixture(t);
  const {request,decide}=await x.stage("start-orc",{model:"haiku",effort:"low"});
  await x.tick(decide());
  const confirmation=x.published.find(p=>p.id===request.id && p.status==="ready");
  assert.equal(confirmation.status,"ready");
  const {sessionId,generation,model,effort,approvalMode,sandbox}=JSON.parse(confirmation.text);
  assert.equal(x.bindings.get("fleet:peer:"+sessionId).sessionId,sessionId);
  assert.deepEqual({generation,model,effort,approvalMode,sandbox},
    {generation:1,model:"haiku",effort:"low",approvalMode:"auto",sandbox:"workspace-write"});
  await x.tick();
  x.answer(request.id,"READY");await x.tick();
  assert.equal(x.packet(request.id).text,"READY");
  assert.equal(x.launches.length,1);assert.equal(x.prompts.length,1);
});

for (const action of ["start-worker","start-orc"]) for (const channel of ["text","voice-transcript"]) {
  test(action+" paired "+channel+" launches once, monitors, steers and collects through the broker",async t=>{
    const x=await fixture(t), orc=action==="start-orc";
    if (!orc) x.primary.grant.capabilities=[];
    const {request,approval,decide}=await x.stage(action);
    assert.equal(approval.protocol,launchProtocol);
    assert.equal(approval.role,orc?"orchestrator":"worker");
    assert.equal(approval.scope,orc?"fleet":"top-level");
    assert.equal(approval.approvalMode,"auto");
    assert.equal(approval.sandbox,"workspace-write");
    const decision=decide({channel,quote:"YES."});
    await x.reopen();
    const accepted=await x.tick(decision);
    assert.equal(accepted.status,"completed",JSON.stringify([x.published,x.warnings]));
    const confirmed=x.published.find(p=>p.id===request.id && p.status==="ready");
    assert.equal(confirmed.status,"ready",JSON.stringify([x.published,x.warnings]));
    const {handle,method}=JSON.parse(confirmed.text);
    assert.deepEqual(JSON.parse(accepted.text).handle,handle);
    assert.equal(method,orc?"orchestrator.create":"session.start");
    assert.deepEqual(handle,{target:"desk",launchId:request.id,sessionId:x.registry.list()[0].id,generation:1});
    const proof=x.consent(request.id);
    assert.equal(proof.quote,"YES.");assert.equal(proof.channel,channel);
    assert.equal(proof.keyId,keyId(x.key.publicKey));assert.deepEqual(proof.summary,approval);
    assert.equal(proof.decisionId,decision.id);assert.equal(proof.expiresAt,x.clock()+120_000);
    assert.equal(x.receipt(request.id).brokerId,handle.sessionId);
    assert.equal(x.receipt(request.id).lastProvenStep,"queued");
    assert.equal(x.launches.length,1);
    assert.deepEqual(x.launches[0].args,["--permission-mode","auto"]);
    assert.equal(x.prompts.length,1);
    assert.deepEqual(x.published.filter(p=>p.id===request.id).map(p=>p.status),
      ["approval","ready","sending","forwarded"]);
    const args=x.frames.find(f=>f.method===method).params;
    assert.deepEqual(args,{provider:"claude",cwd:join(x.root,request.id),model:"sonnet",effort:"high",
      ...(orc?{projectRoot:null,scope:"fleet",approvalMode:"auto"}:
        {name:"501 desk "+request.id,kind:"worker",detached:true,sandbox:"workspace-write",approvalMode:"auto"})});
    assert.deepEqual(args,proof.request);
    if (orc) {
      assert.equal(x.bindings.get("fleet:peer:"+handle.sessionId).kind,"peer");
      assert.equal(x.bindings.get("fleet"),x.primary);
      for (const frame of x.frames.filter(f=>f.method==="orchestrator.peerCreate"))
        assert.deepEqual(frame.params,{scope:"fleet",cwd:args.cwd});
    }
    await x.reopen();await x.tick();
    assert.equal(x.packet(request.id).status,"forwarded");
    assert.ok(x.prompts[0].includes(request.text));
    x.answer(request.id,"first receipt");await x.tick();
    assert.equal(x.packet(request.id).text,"first receipt");
    assert.equal(x.receipt(request.id).lastProvenStep,"replied");
    const status=JSON.parse((await x.tick(command({action:"status",target:"desk",handle}))).text);
    assert.equal(status.state,"active");assert.deepEqual(status.handle,handle);
    const next=command({action:"message",target:"desk",handle,inReplyTo:request.id,text:"Use the same thread."});
    await x.tick(next);await x.reopen();
    assert.equal(x.prompts.length,2);
    x.answer(next.id,"second receipt");await x.tick();
    const result=JSON.parse((await x.tick(command({action:"result",requestId:next.id}))).text);
    assert.deepEqual(result.handle,handle);assert.equal(result.text,"second receipt");
    assert.equal(result.status,"reply");
    assert.equal((await x.tick(decide())).status,"rejected");
    await x.tick(decision);await x.reopen();await x.tick();
    assert.equal(x.launches.length,1);assert.equal(x.prompts.length,2);
    const sends=x.frames.filter(f=>f.method==="session.submit");
    assert.equal(sends.length,2);
    for (const [i,{params}] of sends.entries()) assert.deepEqual(params,{
      sessionId:handle.sessionId,expectedGeneration:1,readyMessage:x.prompts[i].trimEnd()});
    assert.ok(x.frames.every(f=>[method,"session.list","session.submit",...(orc?["orchestrator.peerCreate"]:[])].includes(f.method)));
    assert.ok(!JSON.stringify(x.published).includes(x.root));
  });
}

test("owner dispatch remains worker consent, never a peer approval, even with no grant",async t=>{
  const x=await fixture(t);
  x.primary.grant.capabilities=[];
  const worker=launch(),orc=launch("start-orc",{target:"peer"});
  assert.equal((await x.tick(worker)).status,"forwarded");
  assert.equal(x.consent(worker.id).kind,"dispatch");
  assert.equal(x.consent(worker.id).quote,undefined);
  assert.deepEqual(x.launches[0].args,["--permission-mode","auto"]);
  const review=await x.tick(orc);
  assert.equal(review.status,"approval");
  const approval=JSON.parse(review.text);
  assert.equal(approval.protocol,"cyberdeck-dot-orc-v1");
  const decide=()=>signDecision(x.key.privateKey,{command:orc,approval,quote:"Yes!"},x.clock());
  assert.equal((await x.tick(decide())).status,"rejected");
  assert.equal(x.launches.length,1);
  assert.equal(x.frames.filter(f=>f.method==="orchestrator.create").length,0);
  x.primary.grant.capabilities=["orchestrator.create"];
  await x.reopen();await x.tick();
  assert.equal(x.launches.length,1);
  assert.equal((await x.tick(decide())).status,"completed");
  assert.equal(x.launches.length,2);
  assert.equal(x.packet(orc.id).status,"forwarded");
});

test("the paired CLI requires an exact current-chat answer and a valid signature",async t=>{
  const x=await fixture(t),{input}=await x.stage("start-orc");
  const keyFile=join(x.root,"synthetic.pem");
  writeFileSync(keyFile,x.key.privateKey.export({format:"pem",type:"pkcs8"}),{mode:0o600,flag:"wx"});
  const script=fileURLToPath(new URL("./pilot-dot.mjs",import.meta.url));
  const signed=JSON.parse(execFileSync(process.execPath,[script,"decide",keyFile],{
    input:JSON.stringify({...input,channel:"voice-transcript",quote:"yEs!"}),encoding:"utf8",
  }));
  assert.equal(signed.quote,"yEs!");assert.equal(signed.channel,"voice-transcript");
  const {signature,...unsigned}=signed;
  assert.equal(readCommand(x.envelope(unsigned),x.config,x.clock()),null);
  for (const patch of [{channel:"handoff"},{channel:"comment"},{channel:undefined},{conversationId:randomUUID()},
    {quote:""},{quote:"Yes if it looks okay"},{quote:"he said yes"},{quote:"yes\nno"},{quote:"yes",standing:true},
    {command:{...input.command,text:"another brief"}},{approval:{...input.approval,role:"worker"}}])
    assert.throws(()=>signDecision(x.key.privateKey,{...input,...patch},x.clock()));
  assert.equal((await x.tick(command({action:"message",text:"Yes!",target:"desk"}))).status,"rejected");
  assert.equal(x.launches.length,0);
  assert.equal((await x.tick(signed)).status,"completed");
  assert.equal(x.launches.length,1);
});

test("no terminal downgrade, launch-field injection or unpaired voice assertion",async t=>{
  const x=await fixture(t);
  const {request}=await x.stage("start-orc");
  let asked=false;
  await assert.rejects(review({...x,id:request.id,enabled:x.deck.peerEnabled,create:x.deck.createOrc,
    ask:async()=>{asked=true;return "yes"}}),/Unverified/);
  assert.equal(asked,false);
  for (const change of [{approval:"yes"},{conversationId:"a"},{approval:undefined},
    {approvalMode:"auto"},{role:"orchestrator"},{approval:"paired",conversationId:undefined},
    {channel:"voice-transcript",quote:"Yes"},{scope:"fleet"},{actorSessionId:randomUUID()}])
    assert.equal(readCommand(x.envelope({...request,...change}),x.config,x.clock()),null);
  assert.equal(readCommand(x.envelope(request),{...x.config,direct:{...x.config.direct,dot:undefined}},x.clock()),null);
  assert.deepEqual(x.launches,[]);
});

for (const action of ["start-worker","start-orc"]) {
  test(action+" signed denial consumes the pending launch even while the grant is disabled",async t=>{
    const x=await fixture(t),{decide,request}=await x.stage(action);
    x.primary.grant.capabilities=[];
    assert.equal(JSON.parse((await x.tick(decide({quote:"No."}))).text).status,"declined");
    assert.equal(x.packet(request.id).status,"rejected");
    x.primary.grant.capabilities=["orchestrator.create"];
    await x.reopen();assert.equal((await x.tick(decide())).status,"rejected");
    assert.deepEqual(x.frames,[]);
  });
  test(action+" signed fields and operator-visible plan are immutable",async t=>{
    const x=await fixture(t),{decide,approval,request}=await x.stage(action);
    for (const patch of [{quote:"yes"},{channel:"voice-transcript"},{conversationId:randomUUID()},
      {challenge:"f".repeat(64)},{issuedAt:x.clock()-1,expiresAt:x.clock()+119999},{expiresAt:x.clock()+1},
      {keyId:"c".repeat(64)},{requestId:randomUUID()},{id:randomUUID()},{signature:"B".repeat(86)}]) {
      assert.equal((await x.tick({...decide(),...patch})).status,"rejected");
    }
    for (const patch of [{issue:2},{expiresAt:approval.expiresAt-1}])
      assert.equal((await x.tick(decide({approval:{...approval,...patch}}))).status,"rejected");
    for (const patch of [{text:"changed"},{target:"next"},{model:"opus"},{provider:"cursor"},{workspace:"other"},
      {effort:"low"},{action:action==="start-worker"?"start-orc":"start-worker"}])
      assert.throws(()=>decide({command:{...request,...patch}}));
    assert.equal(x.packet(request.id).status,"approval");
    assert.deepEqual(x.frames,[]);
  });
}

for (const failure of ["expired","expired-original","key-revoked","catalog-changed","issue-changed",
  "withdrawn","decision-withdrawn","grant-revoked","key-revoked-at-create","expired-at-create",
  "withdrawn-at-create","decision-withdrawn-at-create"]) {
  test("paired Orc refuses "+failure+" before broker creation",async t=>{
    const x=await fixture(t),{decide}=await x.stage("start-orc"),d=decide();
    if (failure==="expired") x.advance(120_000);
    if (failure==="expired-original") x.advance(900_000);
    if (failure==="catalog-changed") x.save("providers.json",[]);
    if (failure==="issue-changed") x.issues[0].body=x.issues[0].body.replace("fixture","different");
    if (failure==="withdrawn") x.controls.withdraw=1;
    if (failure==="decision-withdrawn") x.controls.withdraw=2;
    const revoke=()=>{delete x.local.direct.dot;x.save("config.json",x.local)};
    if (failure==="key-revoked") revoke();
    let queries=0;
    x.controls.onReply=f=>{
      if (f.method!=="orchestrator.peerCreate") return;
      queries++;
      if (failure==="grant-revoked" && queries===1) x.primary.grant.capabilities=[];
      if (failure==="key-revoked-at-create" && queries===2) revoke();
      if (failure==="expired-at-create" && queries===2) x.advance(120_000);
      if (failure==="withdrawn-at-create" && queries===2) x.controls.withdraw=1;
      if (failure==="decision-withdrawn-at-create" && queries===2) x.controls.withdraw=2;
    };
    await x.tick(d);await x.reopen();await x.tick();
    assert.ok(!x.frames.some(f=>f.method==="orchestrator.create"));
    assert.equal(x.launches.length,0);
    assert.equal(x.prompts.length,0);
    if (failure.endsWith("at-create") || failure==="grant-revoked") assert.equal(queries,2);
  });
}

for (const drop of ["session.start","session.submit","orchestrator.create","session.list"]) {
  test("lost "+drop+" response never repeats the launch or submission",async t=>{
    const x=await fixture(t), orc=drop==="orchestrator.create";
    const {decide,request}=await x.stage(orc?"start-orc":"start-worker");
    const decision=decide();
    x.controls.drop=drop;
    await x.tick(decision);await x.tick();
    const status=x.packet(request.id).status;
    assert.equal(status,drop==="session.start"?"forwarded":"unknown");
    x.controls.drop=null;
    await x.reopen();await x.tick();await x.tick(decision);
    await x.tick(launch(request.action));
    assert.equal(x.launches.length,1);
    assert.equal(x.prompts.length,drop==="session.start" || drop==="session.submit"?1:0);
    assert.equal(x.frames.filter(f=>f.method===drop).length,1);
  });
}

for (const corrupt of ["peer-id","binding","generation","duplicate","socket"]) {
  test("unverified "+corrupt+" blocks delivery and cannot be repaired by replay",async t=>{
    const x=await fixture(t),{decide,request}=await x.stage("start-orc");
    if (corrupt==="socket") x.controls.mode=0o660;
    x.controls.onReply=({method},{result})=>{
      if (method==="orchestrator.create" && corrupt==="peer-id") result.session.id=randomUUID();
      if (method==="orchestrator.create" && corrupt==="binding") result.binding.kind="primary";
      if (method==="session.list" && corrupt==="generation") result[0].generation++;
      if (method==="session.list" && corrupt==="duplicate") result.push({...result[0]});
    };
    const d=decide();
    await x.tick(d);await x.tick();
    x.controls.mode=0o600;x.controls.onReply=undefined;
    await x.reopen();await x.tick(d);
    assert.equal(x.launches.length,corrupt==="socket"?0:1);
    assert.equal(x.prompts.length,0);
    assert.equal(x.packet(request.id).status,corrupt==="socket"?"approval":"unknown");
  });
}

test("scope mismatches, replay and human control cannot steer even a verified session",async t=>{
  const x=await fixture(t),first=launch();
  await x.tick(first);
  const {handle}=JSON.parse((await x.tick(command({action:"status",target:"desk"}))).text);
  const message={action:"message",target:"desk",text:"Next",handle};
  for (const patch of [{generation:2},{sessionId:randomUUID()},{launchId:randomUUID()}])
    assert.equal((await x.tick(command({...message,handle:{...handle,...patch}}))).status,"rejected");
  assert.equal((await x.tick(command({...message,inReplyTo:randomUUID()}))).status,"rejected");
  x.controls.onReply=({method},{result})=>{if(method==="session.list") result[0].attachmentState="controlled"};
  assert.equal((await x.tick(command(message))).status,"rejected");
  x.controls.onReply=undefined;
  x.local.targets.desk={sessionId:randomUUID(),generation:1,provider:"claude",model:"sonnet"};
  x.save("config.json",x.local);
  await x.reopen(true);
  assert.equal((await x.tick(command(message))).status,"rejected");
  await x.reopen();await x.tick(first);
  assert.equal(x.launches.length,1);assert.equal(x.prompts.length,1);
});

test("a relay crash immediately after consuming paired consent recovers as unknown, never approval",async t=>{
  const x=await fixture(t),{request,decide}=await x.stage("start-orc");
  const consume=x.ledger.authorize;
  x.ledger.authorize=(...args)=>{consume(...args);throw Error("simulated crash")};
  await x.tick(decide());
  assert.equal(x.receipt(request.id).dispatchState,"claimed");
  await x.reopen();await x.tick(decide());
  assert.equal(x.packet(request.id).status,"unknown");
  assert.equal(x.receipt(request.id).dispatchState,"unknown");
  assert.equal(x.launches.length,0);
});

test("two simultaneous collects cannot both submit the first approved brief",async t=>{
  const x=await fixture(t),{request,decide}=await x.stage();
  await x.approveOnly(decide());
  assert.equal(x.packet(request.id).status,"ready");
  await Promise.all([x.relay.tick(),x.relay.tick()]);
  assert.equal(x.prompts.length,1);
  assert.equal(x.packet(request.id).status,"forwarded");
  await x.reopen();await x.tick();
  assert.equal(x.prompts.length,1);
});

for (const code of ["ORCHESTRATOR_SELECTION_UNSUPPORTED","MODEL_NOT_ADVERTISED","EFFORT_NOT_SUPPORTED",
  "CLAUDE_WORKSPACE_TRUST_REQUIRED","CLAUDE_EXTERNAL_IMPORT_DECISION_REQUIRED","INTERNAL_ERROR"]) {
  test("broker receipt reports "+code+" at the correct certainty level",async t=>{
    const x=await fixture(t);
    x.controls.failStart=Object.assign(new Error("private diagnostics"),{code});
    const packet=await x.tick(launch());
    assert.equal(packet.status,code==="INTERNAL_ERROR"?"unknown":"rejected");
    if(code!=="INTERNAL_ERROR") assert.ok(packet.text.includes(code));
    assert.doesNotMatch(packet.text,/private diagnostics/);
    assert.equal(x.launches.length,0);assert.equal(x.prompts.length,0);
  });
}

test("a correlated broker refusal exposes only the safe code and never falls back to CLI",async t=>{
  const x=await fixture(t);
  x.controls.failStart=Object.assign(new Error("private diagnostics"),{code:"INVALID_REQUEST"});
  const refused=await x.tick(launch());
  assert.equal(refused.status,"rejected");
  assert.match(refused.text,/session\.start refused \(INVALID_REQUEST\)/);
  assert.doesNotMatch(JSON.stringify(x.published),/private diagnostics/);
  assert.equal(x.launches.length,0);assert.equal(x.prompts.length,0);
});

for (const change of ["expired","revoked-key","replaced-key","grant-off"]) {
  test("a verified Orc awaiting the first brief is fenced across restart on "+change,async t=>{
    const x=await fixture(t),{request,decide}=await x.stage("start-orc");
    await x.approveOnly(decide());
    assert.equal(x.packet(request.id).status,"ready");
    if (change==="expired") x.advance(120_000);
    if (change==="revoked-key") delete x.local.direct.dot;
    if (change==="replaced-key") x.local.direct.dot.publicKey=generateKeyPairSync("ed25519").publicKey
      .export({format:"der",type:"spki"}).toString("base64url");
    if (change==="grant-off") x.primary.grant.capabilities=[];
    x.save("config.json",x.local);
    await x.reopen(true);await x.tick();await x.tick();
    assert.equal(x.packet(request.id).status,"rejected");
    assert.equal(x.receipt(request.id).lastProvenStep,"launched");
    assert.equal(x.launches.length,1);assert.equal(x.prompts.length,0);
  });
}
